//! `clip` v1 binary. Hotkey-driven screen+mic recording → mp4.

use anyhow::{Context as _, Result};
use clap::Parser;
use clip::camera;
use clip::composite;
use clip::config::{Cli, Config};
use clip::encoder::{AudioEncoder, VideoEncoder};
use clip::filename::recording_path;
use clip::hotkey::{self, HotkeyEvent};
use clip::mux::{Muxer, StreamInit};
use clip::portal;
use clip::pw::audio::AudioFormat;
use clip::pw::video::VideoFormat;
use clip::shutdown::Shutdown;
use clip::types::{AudioMsg, FrameMsg, PacketMsg, StreamKind};
use clip::{filename, pw};
use crossbeam_channel::{bounded, unbounded};
use ffmpeg_next::format::Pixel;
use std::path::PathBuf;
use std::process::Command;
use std::thread;
use std::time::Duration;
use time::OffsetDateTime;
use tracing_subscriber::EnvFilter;

const VIDEO_FALLBACK_FPS: u32 = 60;
const AUDIO_BITRATE_KBPS: u32 = 192;

fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("clip=info")),
        )
        .init();

    ffmpeg_next::init().context("ffmpeg init")?;

    let cli = Cli::parse();
    let config = Config::from_cli(cli);
    tracing::info!(
        output_dir = %config.output_dir.display(),
        codec = ?config.codec,
        hotkey = %config.hotkey,
        "clip starting"
    );

    if config.dry_run {
        tracing::info!("dry-run requested; doing portal handshake only");
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?;
        let token_path = portal_token_path();
        let handle = runtime.block_on(portal::open(token_path.as_deref()))?;
        tracing::info!(node_id = handle.node_id, "portal opened successfully");
        return Ok(());
    }

    let (hotkey_tx, hotkey_rx) = unbounded::<HotkeyEvent>();
    hotkey::spawn(&config.hotkey, HotkeyEvent::ToggleScreen, hotkey_tx.clone())?;
    hotkey::spawn(&config.camera_hotkey, HotkeyEvent::ToggleCamera, hotkey_tx.clone())?;
    hotkey::spawn(&config.dual_hotkey, HotkeyEvent::ToggleDual, hotkey_tx)?;

    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()?;
    let mut active = ActiveSession::None;

    tracing::info!(
        screen_hotkey = %config.hotkey,
        camera_hotkey = %config.camera_hotkey,
        dual_hotkey = %config.dual_hotkey,
        "{}=screen, {}=camera, {}=dual (Ctrl-C to exit)",
        config.hotkey,
        config.camera_hotkey,
        config.dual_hotkey,
    );

    for evt in hotkey_rx {
        active = match (active, evt) {
            // Toggle off — same key as the active session.
            (ActiveSession::Screen(s), HotkeyEvent::ToggleScreen) => {
                tracing::info!("hotkey: stopping screen");
                let _ = s.stop();
                ActiveSession::None
            }
            (ActiveSession::Camera(s), HotkeyEvent::ToggleCamera) => {
                tracing::info!("hotkey: stopping camera");
                let _ = s.stop();
                ActiveSession::None
            }
            (ActiveSession::Dual(d), HotkeyEvent::ToggleDual) => {
                tracing::info!("hotkey: stopping dual (will merge in background)");
                if let Err(e) = d.stop(&config) {
                    tracing::error!("dual stop failed: {e:#}");
                }
                ActiveSession::None
            }
            // Wrong key while busy — keep current session.
            (busy @ ActiveSession::Screen(_), pressed)
            | (busy @ ActiveSession::Camera(_), pressed)
            | (busy @ ActiveSession::Dual(_), pressed) => {
                tracing::warn!(?pressed, "another session is active; stop it first");
                busy
            }
            // Idle → start.
            (ActiveSession::None, HotkeyEvent::ToggleScreen) => {
                tracing::info!("hotkey: starting screen session");
                match RecordingSession::start_screen(&runtime, &config) {
                    Ok(s) => ActiveSession::Screen(s),
                    Err(e) => {
                        tracing::error!("screen start failed: {e:#}");
                        ActiveSession::None
                    }
                }
            }
            (ActiveSession::None, HotkeyEvent::ToggleCamera) => {
                tracing::info!("hotkey: starting camera-only session");
                match RecordingSession::start_camera_only(&config) {
                    Ok(s) => ActiveSession::Camera(s),
                    Err(e) => {
                        tracing::error!("camera start failed: {e:#}");
                        ActiveSession::None
                    }
                }
            }
            (ActiveSession::None, HotkeyEvent::ToggleDual) => {
                tracing::info!("hotkey: starting dual session");
                match DualSession::start(&runtime, &config) {
                    Ok(d) => ActiveSession::Dual(d),
                    Err(e) => {
                        tracing::error!("dual start failed: {e:#}");
                        ActiveSession::None
                    }
                }
            }
        }
    }
    Ok(())
}

/// What we're currently recording (or not).
enum ActiveSession {
    None,
    Screen(RecordingSession),
    Camera(RecordingSession),
    Dual(DualSession),
}

/// Both a screen recording and a camera recording running in parallel as
/// independent sessions. Each writes its own MP4. On stop, both finalize
/// then an ffmpeg overlay job merges them into a third MP4.
struct DualSession {
    screen: RecordingSession,
    camera: RecordingSession,
}

impl DualSession {
    fn start(runtime: &tokio::runtime::Runtime, config: &Config) -> Result<Self> {
        let screen = RecordingSession::start_screen(runtime, config)
            .context("dual: starting screen sub-session")?;
        let camera = RecordingSession::start_camera_only(config).map_err(|e| {
            // If camera fails, tear down screen so we don't leak.
            let _ = screen_stop_silent(&screen);
            anyhow::anyhow!("dual: starting camera sub-session: {e:#}")
        })?;
        Ok(Self { screen, camera })
    }

    fn stop(self, config: &Config) -> Result<()> {
        let screen_path = self.screen.path.clone();
        let camera_path = self.camera.path.clone();
        // Stop both serially — joining each waits for its own mux thread
        // to write its trailer, which is exactly what we need before merge.
        self.screen.stop().ok();
        self.camera.stop().ok();
        spawn_merge(screen_path, camera_path, config);
        Ok(())
    }
}

/// Spawn the ffmpeg overlay job in the background; do not block the hotkey
/// loop. Logs the result via tracing.
fn spawn_merge(screen_path: PathBuf, camera_path: PathBuf, config: &Config) {
    let pip_w = config.pip_w;
    let pip_h = config.pip_h;
    let pip_x = config.pip_x;
    let pip_y = config.pip_y;
    let pip_margin = config.pip_margin;
    let out_dir = config.output_dir.clone();
    thread::Builder::new()
        .name("merge".into())
        .spawn(move || {
            if let Err(e) = run_merge(
                &screen_path,
                &camera_path,
                &out_dir,
                pip_w,
                pip_h,
                pip_x,
                pip_y,
                pip_margin,
            ) {
                tracing::error!("dual merge failed: {e:#}");
            }
        })
        .expect("spawn merge thread");
}

fn run_merge(
    screen_path: &std::path::Path,
    camera_path: &std::path::Path,
    out_dir: &std::path::Path,
    pip_w: u32,
    pip_h: u32,
    pip_x: Option<i32>,
    pip_y: Option<i32>,
    pip_margin: u32,
) -> Result<()> {
    // Probe screen resolution so we can place the PIP relative to the
    // screen's bottom-right by default.
    let (screen_w, screen_h) = ffprobe_dimensions(screen_path)
        .unwrap_or((1920, 1080));
    let (overlay_x, overlay_y) = match (pip_x, pip_y) {
        (Some(x), Some(y)) => (x, y),
        _ => composite::default_position(screen_w, screen_h, pip_w, pip_h, pip_margin),
    };

    let now = OffsetDateTime::now_local().unwrap_or_else(|_| OffsetDateTime::now_utc());
    let base = recording_path(out_dir, now);
    let stem = base.file_stem().unwrap().to_string_lossy().into_owned();
    let mut output = base.with_file_name(format!("combined-{stem}.mp4"));
    let mut suffix = 1u32;
    while output.exists() {
        output = filename::with_suffix(
            &base.with_file_name(format!("combined-{stem}.mp4")),
            suffix,
        );
        suffix += 1;
    }

    let filter = format!(
        "[1:v]scale={w}:{h}[cam];[0:v][cam]overlay={x}:{y}",
        w = pip_w,
        h = pip_h,
        x = overlay_x,
        y = overlay_y,
    );

    tracing::info!(
        screen = %screen_path.display(),
        camera = %camera_path.display(),
        output = %output.display(),
        filter = %filter,
        "merging dual recording"
    );

    let status = Command::new("ffmpeg")
        .args([
            "-y",
            "-hide_banner",
            "-loglevel",
            "warning",
            "-i",
            screen_path.to_str().context("screen path not utf-8")?,
            "-i",
            camera_path.to_str().context("camera path not utf-8")?,
            "-filter_complex",
            &filter,
            "-c:v",
            "h264_nvenc",
            "-preset",
            "p4",
            "-b:v",
            "16M",
            "-map",
            "0:a?",
            "-c:a",
            "copy",
            "-movflags",
            "+faststart",
            output.to_str().context("output path not utf-8")?,
        ])
        .status()
        .context("running ffmpeg")?;
    if !status.success() {
        anyhow::bail!("ffmpeg exited with status {status}");
    }
    tracing::info!(output = %output.display(), "merge complete");
    Ok(())
}

fn ffprobe_dimensions(path: &std::path::Path) -> Option<(u32, u32)> {
    let out = Command::new("ffprobe")
        .args([
            "-v",
            "error",
            "-select_streams",
            "v:0",
            "-show_entries",
            "stream=width,height",
            "-of",
            "csv=p=0:s=x",
            path.to_str()?,
        ])
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let s = String::from_utf8_lossy(&out.stdout);
    let s = s.trim();
    let (w, h) = s.split_once('x')?;
    Some((w.parse().ok()?, h.parse().ok()?))
}

fn screen_stop_silent(_s: &RecordingSession) -> Result<()> {
    // RecordingSession::stop consumes self. For dual-start failure we want a
    // best-effort signal without consuming, so just signal shutdown.
    _s.shutdown.signal();
    Ok(())
}

/// One in-flight recording. Owns the shutdown handle and all the worker
/// thread join handles. Dropping the session without calling `stop` leaks
/// threads but does not corrupt files — every worker's drop path is
/// resilient to channel hangup.
struct RecordingSession {
    shutdown: Shutdown,
    handles: Vec<thread::JoinHandle<()>>,
    path: PathBuf,
}

impl RecordingSession {
    fn start_screen(runtime: &tokio::runtime::Runtime, config: &Config) -> Result<Self> {
        // 1. Portal handshake — synchronously block until the user picks a monitor.
        let token_path = portal_token_path();
        let portal_handle = runtime
            .block_on(portal::open(token_path.as_deref()))
            .context("portal handshake")?;
        let pw_fd = portal_handle.pw_fd;
        let node_id = portal_handle.node_id;
        tracing::info!(node_id, "portal: monitor selected");

        // 2. Channels.
        let (frame_tx, frame_rx) = bounded::<FrameMsg>(4);
        let (audio_tx, audio_rx) = bounded::<AudioMsg>(128);
        let (packet_tx, packet_rx) = bounded::<PacketMsg>(256);
        let (video_fmt_tx, video_fmt_rx) = bounded::<VideoFormat>(1);
        let (audio_fmt_tx, audio_fmt_rx) = bounded::<AudioFormat>(1);

        let shutdown = Shutdown::new();
        let epoch_ns = monotonic_ns();
        let mut handles = Vec::new();

        // 3. PipeWire video thread (will send format then frames).
        {
            let s = shutdown.clone();
            let h = thread::Builder::new()
                .name("pw-video".into())
                .spawn(move || {
                    if let Err(e) =
                        pw::video::run(pw_fd, node_id, frame_tx, video_fmt_tx, s, epoch_ns)
                    {
                        tracing::error!("pw video: {e:#}");
                    }
                })
                .context("spawn pw-video")?;
            handles.push(h);
        }

        // 4. PipeWire audio thread.
        {
            let s = shutdown.clone();
            let h = thread::Builder::new()
                .name("pw-audio".into())
                .spawn(move || {
                    if let Err(e) = pw::audio::run(audio_tx, audio_fmt_tx, s, epoch_ns) {
                        tracing::error!("pw audio: {e:#}");
                    }
                })
                .context("spawn pw-audio")?;
            handles.push(h);
        }

        // 5. Wait for both formats. Portal/Mutter typically reports
        // `fps_num=0/fps_denom=1` for VFR — fall back to a sane tick rate
        // so the encoder has fine-grained time_base for variable arrivals.
        let v_fmt = video_fmt_rx
            .recv_timeout(Duration::from_secs(10))
            .context("timed out waiting for video format from PipeWire")?;
        let fps = if v_fmt.fps_denom == 0 || v_fmt.fps_num == 0 {
            VIDEO_FALLBACK_FPS
        } else {
            (v_fmt.fps_num / v_fmt.fps_denom).max(1)
        };
        tracing::info!(width = v_fmt.width, height = v_fmt.height, fps, "video format ready");

        let a_fmt = audio_fmt_rx
            .recv_timeout(Duration::from_secs(10))
            .context("timed out waiting for audio format from PipeWire")?;
        tracing::info!(rate = a_fmt.rate, channels = a_fmt.channels, "audio format ready");

        // 6. Encoders. Screen path uses preset "p4" (medium) because the
        // 4K BGRA → YUV420 swscale + NVENC pipeline is the bottleneck and
        // we'd rather match Mutter's frame cadence than queue up.
        let mut video_enc = VideoEncoder::new(
            config.codec.nvenc_name(),
            v_fmt.width,
            v_fmt.height,
            fps,
            config.bitrate_kbps,
            Pixel::BGRA,
            true,
            "p4",
        )
        .context("creating video encoder")?;
        let audio_channels = a_fmt.channels.clamp(1, 2);
        let mut audio_enc = AudioEncoder::new(
            a_fmt.rate,
            audio_channels,
            AUDIO_BITRATE_KBPS,
            true,
        )
        .context("creating audio encoder")?;

        // 7. Output path + muxer.
        let now =
            OffsetDateTime::now_local().unwrap_or_else(|_| OffsetDateTime::now_utc());
        let mut path = recording_path(&config.output_dir, now);
        let mut suffix = 1u32;
        while path.exists() {
            path = filename::with_suffix(&recording_path(&config.output_dir, now), suffix);
            suffix += 1;
        }
        std::fs::create_dir_all(&config.output_dir).context("creating output dir")?;
        let muxer = Muxer::create(
            &path,
            StreamInit {
                video_encoder: video_enc.encoder_ref(),
                video_time_base: video_enc.time_base(),
                audio_encoder: audio_enc.encoder_ref(),
                audio_time_base: audio_enc.time_base(),
            },
        )
        .context("creating muxer")?;
        tracing::info!(path = %path.display(), "recording");

        // 8. Video encoder thread (screen-only; no PIP composite in v2.3).
        {
            let packet_tx_v = packet_tx.clone();
            let h = thread::Builder::new()
                .name("enc-video".into())
                .spawn(move || {
                    for frame in frame_rx {
                        let pts_ticks = frame.pts_ns / 1_000;
                        match video_enc.encode(&frame.bytes, frame.stride, pts_ticks) {
                            Ok(packets) => {
                                for pkt in packets {
                                    let _ = packet_tx_v.send(PacketMsg {
                                        packet: pkt,
                                        stream: StreamKind::Video,
                                    });
                                }
                            }
                            Err(e) => {
                                tracing::error!("video encode: {e:#}");
                                break;
                            }
                        }
                    }
                    if let Ok(packets) = video_enc.flush() {
                        for pkt in packets {
                            let _ = packet_tx_v.send(PacketMsg {
                                packet: pkt,
                                stream: StreamKind::Video,
                            });
                        }
                    }
                })
                .context("spawn enc-video")?;
            handles.push(h);
        }

        // 9. Audio encoder thread.
        {
            let packet_tx_a = packet_tx.clone();
            let h = thread::Builder::new()
                .name("enc-audio".into())
                .spawn(move || {
                    for chunk in audio_rx {
                        match audio_enc.encode(&chunk.samples) {
                            Ok(packets) => {
                                for pkt in packets {
                                    let _ = packet_tx_a.send(PacketMsg {
                                        packet: pkt,
                                        stream: StreamKind::Audio,
                                    });
                                }
                            }
                            Err(e) => {
                                tracing::error!("audio encode: {e:#}");
                                break;
                            }
                        }
                    }
                    if let Ok(packets) = audio_enc.flush() {
                        for pkt in packets {
                            let _ = packet_tx_a.send(PacketMsg {
                                packet: pkt,
                                stream: StreamKind::Audio,
                            });
                        }
                    }
                })
                .context("spawn enc-audio")?;
            handles.push(h);
        }
        drop(packet_tx); // close the local sender so the mux thread sees hangup
                        // once both encoder threads finish.

        // 10. Mux thread.
        let path_for_mux = path.clone();
        {
            let h = thread::Builder::new()
                .name("mux".into())
                .spawn(move || {
                    let mut m = muxer;
                    for msg in packet_rx {
                        if let Err(e) = m.write_packet(msg.packet, msg.stream) {
                            tracing::error!("mux write_packet: {e:#}");
                            break;
                        }
                    }
                    if let Err(e) = m.finalize() {
                        tracing::error!("mux finalize: {e:#}");
                    } else {
                        tracing::info!(path = %path_for_mux.display(), "recording complete");
                    }
                })
                .context("spawn mux")?;
            handles.push(h);
        }

        Ok(Self {
            shutdown,
            handles,
            path,
        })
    }

    /// Camera-only recording: V4L2 → AAC mic → MP4. No portal, no
    /// PipeWire screen capture. The camera runs at its native 1920×1080
    /// rate, so the output is consistent 60 fps (no Mutter VFR aliasing).
    fn start_camera_only(config: &Config) -> Result<Self> {
        const CAM_W: u32 = camera::NATIVE_W;
        const CAM_H: u32 = camera::NATIVE_H;
        const CAM_FPS: u32 = 60;

        let (frame_tx, frame_rx) = bounded::<FrameMsg>(4);
        let (audio_tx, audio_rx) = bounded::<AudioMsg>(128);
        let (packet_tx, packet_rx) = bounded::<PacketMsg>(256);
        let (audio_fmt_tx, audio_fmt_rx) = bounded::<AudioFormat>(1);

        let shutdown = Shutdown::new();
        let epoch_ns = monotonic_ns();
        let mut handles = Vec::new();

        // 1. V4L2 camera thread (pushes FrameMsg directly).
        {
            let s = shutdown.clone();
            let device = config.camera.clone();
            let h = thread::Builder::new()
                .name("camera-only".into())
                .spawn(move || {
                    if let Err(e) = camera::run_to_channel(&device, frame_tx, s, epoch_ns) {
                        tracing::error!("camera-only capture: {e:#}");
                    }
                })
                .context("spawn camera-only")?;
            handles.push(h);
        }

        // 2. PipeWire audio thread.
        {
            let s = shutdown.clone();
            let h = thread::Builder::new()
                .name("pw-audio".into())
                .spawn(move || {
                    if let Err(e) = pw::audio::run(audio_tx, audio_fmt_tx, s, epoch_ns) {
                        tracing::error!("pw audio: {e:#}");
                    }
                })
                .context("spawn pw-audio")?;
            handles.push(h);
        }

        // 3. Wait for audio format (camera dims are known up front).
        let a_fmt = audio_fmt_rx
            .recv_timeout(Duration::from_secs(10))
            .context("timed out waiting for audio format from PipeWire")?;
        tracing::info!(rate = a_fmt.rate, channels = a_fmt.channels, "audio format ready");

        // 4. Encoders. Camera-only path takes raw YUYV (no BGRA detour)
        // and uses NVENC preset "p7" (slowest, highest quality) since
        // 1080p60 is a tiny fraction of NVENC's budget on this GPU.
        let mut video_enc = VideoEncoder::new(
            config.codec.nvenc_name(),
            CAM_W,
            CAM_H,
            CAM_FPS,
            config.bitrate_kbps.max(20_000),
            Pixel::YUYV422,
            true,
            "p7",
        )
        .context("creating camera video encoder")?;
        let audio_channels = a_fmt.channels.clamp(1, 2);
        let mut audio_enc = AudioEncoder::new(
            a_fmt.rate,
            audio_channels,
            AUDIO_BITRATE_KBPS,
            true,
        )
        .context("creating audio encoder")?;

        // 5. Output path + muxer (with `cam-` prefix for clarity in ls).
        let now = OffsetDateTime::now_local().unwrap_or_else(|_| OffsetDateTime::now_utc());
        let base = recording_path(&config.output_dir, now);
        let stem = base.file_stem().unwrap().to_string_lossy().into_owned();
        let mut path = base.with_file_name(format!("cam-{stem}.mp4"));
        let mut suffix = 1u32;
        while path.exists() {
            path = filename::with_suffix(
                &base.with_file_name(format!("cam-{stem}.mp4")),
                suffix,
            );
            suffix += 1;
        }
        std::fs::create_dir_all(&config.output_dir).context("creating output dir")?;
        let muxer = Muxer::create(
            &path,
            StreamInit {
                video_encoder: video_enc.encoder_ref(),
                video_time_base: video_enc.time_base(),
                audio_encoder: audio_enc.encoder_ref(),
                audio_time_base: audio_enc.time_base(),
            },
        )
        .context("creating muxer")?;
        tracing::info!(path = %path.display(), "camera recording");

        // 6. Video encoder thread (no composite — camera is the source).
        {
            let packet_tx_v = packet_tx.clone();
            let h = thread::Builder::new()
                .name("enc-camera".into())
                .spawn(move || {
                    for frame in frame_rx {
                        let pts_ticks = frame.pts_ns / 1_000;
                        match video_enc.encode(&frame.bytes, frame.stride, pts_ticks) {
                            Ok(packets) => {
                                for pkt in packets {
                                    let _ = packet_tx_v.send(PacketMsg {
                                        packet: pkt,
                                        stream: StreamKind::Video,
                                    });
                                }
                            }
                            Err(e) => {
                                tracing::error!("camera encode: {e:#}");
                                break;
                            }
                        }
                    }
                    if let Ok(packets) = video_enc.flush() {
                        for pkt in packets {
                            let _ = packet_tx_v.send(PacketMsg {
                                packet: pkt,
                                stream: StreamKind::Video,
                            });
                        }
                    }
                })
                .context("spawn enc-camera")?;
            handles.push(h);
        }

        // 7. Audio encoder thread.
        {
            let packet_tx_a = packet_tx.clone();
            let h = thread::Builder::new()
                .name("enc-audio".into())
                .spawn(move || {
                    for chunk in audio_rx {
                        match audio_enc.encode(&chunk.samples) {
                            Ok(packets) => {
                                for pkt in packets {
                                    let _ = packet_tx_a.send(PacketMsg {
                                        packet: pkt,
                                        stream: StreamKind::Audio,
                                    });
                                }
                            }
                            Err(e) => {
                                tracing::error!("audio encode: {e:#}");
                                break;
                            }
                        }
                    }
                    if let Ok(packets) = audio_enc.flush() {
                        for pkt in packets {
                            let _ = packet_tx_a.send(PacketMsg {
                                packet: pkt,
                                stream: StreamKind::Audio,
                            });
                        }
                    }
                })
                .context("spawn enc-audio")?;
            handles.push(h);
        }
        drop(packet_tx);

        // 8. Mux thread.
        let path_for_mux = path.clone();
        {
            let h = thread::Builder::new()
                .name("mux".into())
                .spawn(move || {
                    let mut m = muxer;
                    for msg in packet_rx {
                        if let Err(e) = m.write_packet(msg.packet, msg.stream) {
                            tracing::error!("mux write_packet: {e:#}");
                            break;
                        }
                    }
                    if let Err(e) = m.finalize() {
                        tracing::error!("mux finalize: {e:#}");
                    } else {
                        tracing::info!(path = %path_for_mux.display(), "camera recording complete");
                    }
                })
                .context("spawn mux")?;
            handles.push(h);
        }

        Ok(Self {
            shutdown,
            handles,
            path,
        })
    }

    fn stop(self) -> Result<()> {
        tracing::info!(path = %self.path.display(), "stopping");
        self.shutdown.signal();
        for h in self.handles {
            let _ = h.join();
        }
        Ok(())
    }
}

/// Path where we persist the screencast restore token across runs so the
/// monitor-picker dialog appears only the first time. Returns `None` if
/// `$HOME` is not set (effectively impossible on a user-session daemon,
/// but kept safe).
fn portal_token_path() -> Option<std::path::PathBuf> {
    std::env::var("HOME")
        .ok()
        .map(|h| std::path::PathBuf::from(h).join(".config/clip/screencast.token"))
}

fn monotonic_ns() -> i64 {
    let mut ts = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    unsafe {
        libc::clock_gettime(libc::CLOCK_MONOTONIC, &mut ts);
    }
    (ts.tv_sec as i64) * 1_000_000_000 + ts.tv_nsec as i64
}
