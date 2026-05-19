//! End-to-end test that exercises VideoEncoder + AudioEncoder + Muxer with
//! synthetic inputs. Produces a real MP4 file and verifies it with ffprobe.
//!
//! Skipped unless `CLIP_GPU_TESTS=1` is set, because it requires NVENC.

use clip::encoder::{AudioEncoder, VideoEncoder};
use clip::mux::{Muxer, StreamInit};
use clip::types::StreamKind;
use ffmpeg_next as ff;
use ff::format::Pixel;
use std::path::PathBuf;
use std::process::Command;

const W: u32 = 640;
const H: u32 = 360;
const FPS: u32 = 60;
const SECONDS: u32 = 2;
const SAMPLE_RATE: u32 = 48_000;
const CHANNELS: u16 = 2;

#[test]
fn synthetic_video_audio_roundtrip_via_nvenc() {
    if std::env::var("CLIP_GPU_TESTS").ok().as_deref() != Some("1") {
        eprintln!("skipping: set CLIP_GPU_TESTS=1 to run (requires NVENC)");
        return;
    }

    ff::init().expect("ffmpeg init");

    let out_path = PathBuf::from("/tmp/clip_synthetic.mp4");
    let _ = std::fs::remove_file(&out_path);

    let mut video =
        VideoEncoder::new("h264_nvenc", W, H, FPS, 4_000, Pixel::BGRA, false, "p4").expect("video enc");
    let mut audio = AudioEncoder::new(SAMPLE_RATE, CHANNELS, 192, false).expect("audio enc");

    let video_packets_path: Vec<_> = {
        // Pre-encode video so we have its parameters before muxer init.
        let total = FPS * SECONDS;
        let mut packets = Vec::new();
        let stride = (W as usize) * 4;
        let mut buf = vec![0u8; stride * H as usize];
        for i in 0..total {
            fill_bgra(&mut buf, W, H, i);
            packets.extend(video.encode(&buf, stride, i as i64).expect("video.encode"));
        }
        packets.extend(video.flush().expect("video.flush"));
        packets
    };

    let audio_packets_path: Vec<_> = {
        let total_samples = SAMPLE_RATE * SECONDS;
        let mut interleaved = Vec::with_capacity((total_samples * CHANNELS as u32) as usize);
        for s in 0..total_samples {
            // 440 Hz tone, both channels in phase
            let t = s as f32 / SAMPLE_RATE as f32;
            let v = (2.0 * std::f32::consts::PI * 440.0 * t).sin() * 0.2;
            for _ in 0..CHANNELS {
                interleaved.push(v);
            }
        }
        let mut packets = audio.encode(&interleaved).expect("audio.encode");
        packets.extend(audio.flush().expect("audio.flush"));
        packets
    };

    {
        let mut muxer = Muxer::create(
            &out_path,
            StreamInit {
                video_encoder: video.encoder_ref(),
                video_time_base: video.time_base(),
                audio_encoder: audio.encoder_ref(),
                audio_time_base: audio.time_base(),
            },
        )
        .expect("muxer create");
        for pkt in video_packets_path {
            muxer.write_packet(pkt, StreamKind::Video).expect("write video");
        }
        for pkt in audio_packets_path {
            muxer.write_packet(pkt, StreamKind::Audio).expect("write audio");
        }
        muxer.finalize().expect("finalize");
    }

    // Probe with ffprobe — easier than re-parsing in Rust.
    let probe = Command::new("ffprobe")
        .args([
            "-v",
            "error",
            "-show_entries",
            "stream=codec_name,codec_type",
            "-of",
            "default=noprint_wrappers=1",
            out_path.to_str().unwrap(),
        ])
        .output()
        .expect("run ffprobe");
    assert!(probe.status.success(), "ffprobe failed");
    let stdout = String::from_utf8_lossy(&probe.stdout);
    assert!(stdout.contains("codec_name=h264"), "expected h264 stream: {stdout}");
    assert!(stdout.contains("codec_name=aac"), "expected aac stream: {stdout}");
    assert!(stdout.contains("codec_type=video"));
    assert!(stdout.contains("codec_type=audio"));

    // moov atom must appear before mdat (faststart).
    let header = std::fs::read(&out_path).expect("read mp4");
    let moov = find_atom(&header, b"moov").expect("moov");
    let mdat = find_atom(&header, b"mdat").expect("mdat");
    assert!(moov < mdat, "expected moov ({moov}) before mdat ({mdat}) for faststart");
}

fn fill_bgra(buf: &mut [u8], w: u32, h: u32, t: u32) {
    let stride = w as usize * 4;
    for y in 0..h as usize {
        for x in 0..w as usize {
            let idx = y * stride + x * 4;
            let r = ((x as u32 + t * 2) & 0xff) as u8;
            let g = ((y as u32 + t * 3) & 0xff) as u8;
            let b = (((x as u32 ^ y as u32) + t) & 0xff) as u8;
            buf[idx] = b;
            buf[idx + 1] = g;
            buf[idx + 2] = r;
            buf[idx + 3] = 0xff;
        }
    }
}

fn find_atom(data: &[u8], name: &[u8; 4]) -> Option<usize> {
    let mut pos = 0;
    while pos + 8 <= data.len() {
        let size = u32::from_be_bytes(data[pos..pos + 4].try_into().ok()?) as usize;
        if &data[pos + 4..pos + 8] == name {
            return Some(pos);
        }
        if size < 8 {
            return None;
        }
        pos = pos.checked_add(size)?;
    }
    None
}
