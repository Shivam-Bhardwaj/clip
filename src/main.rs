//! `clip` v1 binary. Hotkey-driven screen+mic recording → mp4.

use anyhow::{Context as _, Result};
use clap::Parser;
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
        let handle = runtime.block_on(portal::open())?;
        tracing::info!(node_id = handle.node_id, "portal opened successfully");
        return Ok(());
    }

    let (hotkey_tx, hotkey_rx) = unbounded::<HotkeyEvent>();
    hotkey::spawn(&config.hotkey, hotkey_tx)?;

    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()?;
    let mut session: Option<RecordingSession> = None;

    tracing::info!(hotkey = %config.hotkey, "press the hotkey to toggle recording (Ctrl-C to exit)");

    for evt in hotkey_rx {
        match evt {
            HotkeyEvent::Toggle => {
                if let Some(s) = session.take() {
                    tracing::info!("hotkey: stopping");
                    if let Err(e) = s.stop() {
                        tracing::error!("session stop failed: {e:#}");
                    }
                } else {
                    tracing::info!("hotkey: starting");
                    match RecordingSession::start(&runtime, &config) {
                        Ok(s) => session = Some(s),
                        Err(e) => tracing::error!("session start failed: {e:#}"),
                    }
                }
            }
        }
    }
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
    fn start(runtime: &tokio::runtime::Runtime, config: &Config) -> Result<Self> {
        // 1. Portal handshake — synchronously block until the user picks a monitor.
        let portal_handle = runtime
            .block_on(portal::open())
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

        // 6. Encoders.
        let mut video_enc = VideoEncoder::new(
            config.codec.nvenc_name(),
            v_fmt.width,
            v_fmt.height,
            fps,
            config.bitrate_kbps,
            Pixel::BGRA,
            true,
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

        // 8. Video encoder thread.
        {
            let packet_tx_v = packet_tx.clone();
            let h = thread::Builder::new()
                .name("enc-video".into())
                .spawn(move || {
                    for frame in frame_rx {
                        // Convert ns PTS → microsecond ticks (encoder time_base 1/1e6).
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

    fn stop(self) -> Result<()> {
        tracing::info!(path = %self.path.display(), "stopping");
        self.shutdown.signal();
        for h in self.handles {
            let _ = h.join();
        }
        Ok(())
    }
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
