//! NVENC video encoder. Accepts CPU-side BGRx (or similar) frames,
//! converts to YUV420P via libswscale, encodes through `h264_nvenc`
//! (or `hevc_nvenc` / `av1_nvenc` depending on the codec name passed in).
//!
//! v1 uses CPU swscale; the CUDA hwframes zero-copy path is deferred to v1.1.

use anyhow::{Context as _, Result, anyhow};
use ffmpeg_next as ff;
use ff::codec::encoder;
use ff::format::Pixel;
use ff::software::scaling::{Context as SwsContext, flag::Flags as SwsFlags};
use ff::util::frame::video::Video;
use ff::{Dictionary, Packet, Rational};

/// Encoder time_base. Microsecond ticks give us a 1µs PTS resolution while
/// still being safe under i64 for ~292 thousand years. We can't use the
/// framerate as the time_base (1/60 = 16.7ms ticks) because Mutter's VFR
/// pacing routinely delivers two frames inside the same tick, which
/// collapses them to the same PTS and the muxer rejects on DTS collision.
pub const ENCODER_TIME_BASE_DEN: i32 = 1_000_000;

pub struct VideoEncoder {
    encoder: ff::codec::encoder::video::Encoder,
    sws: SwsContext,
    width: u32,
    height: u32,
    yuv_frame: Video,
    src_format: Pixel,
    last_pts: i64,
}

// SAFETY: VideoEncoder is used on a single dedicated encoder thread.
// FFmpeg's SwsContext is reentrant-safe per-context (one context per
// thread, single owner). The ffmpeg-next wrapper omits Send out of caution;
// our use pattern (construct on thread A, send to thread B, then use only
// on thread B) is safe.
unsafe impl Send for VideoEncoder {}

impl VideoEncoder {
    pub fn new(
        codec_name: &str,
        width: u32,
        height: u32,
        framerate: u32,
        bitrate_kbps: u32,
        src_format: Pixel,
        global_header: bool,
        preset: &str,
    ) -> Result<Self> {
        let codec = encoder::find_by_name(codec_name)
            .ok_or_else(|| anyhow!("encoder {codec_name} not found"))?;
        let mut enc = ff::codec::context::Context::new_with_codec(codec)
            .encoder()
            .video()
            .context("creating video encoder context")?;
        enc.set_width(width);
        enc.set_height(height);
        enc.set_format(Pixel::YUV420P);
        enc.set_time_base(Rational::new(1, ENCODER_TIME_BASE_DEN));
        // Frame rate is a *hint* to the rate controller, separate from the
        // time_base. NVENC uses this for bit budget; the actual timestamps
        // come from PTS in the (much finer) encoder time_base.
        enc.set_frame_rate(Some(Rational::new(framerate as i32, 1)));
        enc.set_bit_rate((bitrate_kbps as usize) * 1000);
        enc.set_gop(framerate);
        enc.set_max_b_frames(0);
        if global_header {
            enc.set_flags(ff::codec::flag::Flags::GLOBAL_HEADER);
        }

        let mut opts = Dictionary::new();
        opts.set("preset", preset);
        opts.set("rc", "cbr");
        opts.set("tune", "hq");
        if codec_name == "h264_nvenc" {
            opts.set("profile", "high");
        }
        let encoder = enc.open_with(opts).context("opening encoder")?;

        let sws = SwsContext::get(
            src_format,
            width,
            height,
            Pixel::YUV420P,
            width,
            height,
            SwsFlags::BILINEAR,
        )
        .context("creating swscale context")?;

        Ok(Self {
            encoder,
            sws,
            width,
            height,
            yuv_frame: Video::new(Pixel::YUV420P, width, height),
            src_format,
            last_pts: i64::MIN,
        })
    }

    /// Encode one source-format frame. `pts_ticks` is in the encoder's time
    /// base (`1/framerate`). Returns any packets that came out — may be empty
    /// for the first few frames while NVENC fills its lookahead.
    pub fn encode(&mut self, src_bytes: &[u8], src_stride: usize, pts_ticks: i64) -> Result<Vec<Packet>> {
        let mut src = Video::new(self.src_format, self.width, self.height);
        let dst_stride = src.stride(0);
        let plane = src.data_mut(0);
        let bytes_per_row = self.width as usize * pixel_bytes(self.src_format);
        for y in 0..self.height as usize {
            let src_off = y * src_stride;
            let dst_off = y * dst_stride;
            let end = src_off + bytes_per_row;
            if end > src_bytes.len() {
                return Err(anyhow!(
                    "source buffer too small: need {} bytes, got {}",
                    end,
                    src_bytes.len()
                ));
            }
            plane[dst_off..dst_off + bytes_per_row]
                .copy_from_slice(&src_bytes[src_off..end]);
        }

        self.sws
            .run(&src, &mut self.yuv_frame)
            .context("swscale BGRx→YUV420P")?;
        // Defensive monotonicity: even with µs ticks, two captured frames
        // can in principle land on the same value. Bump by 1µs to keep
        // muxer DTS strictly increasing.
        let pts = if pts_ticks <= self.last_pts {
            self.last_pts + 1
        } else {
            pts_ticks
        };
        self.last_pts = pts;
        self.yuv_frame.set_pts(Some(pts));
        self.encoder.send_frame(&self.yuv_frame).context("send_frame")?;
        self.drain()
    }

    pub fn flush(&mut self) -> Result<Vec<Packet>> {
        self.encoder.send_eof().context("send_eof")?;
        self.drain()
    }

    pub fn time_base(&self) -> Rational {
        Rational::new(1, ENCODER_TIME_BASE_DEN)
    }

    pub fn encoder_ref(&self) -> &ff::codec::encoder::video::Encoder {
        &self.encoder
    }

    fn drain(&mut self) -> Result<Vec<Packet>> {
        let mut out = Vec::new();
        loop {
            let mut pkt = Packet::empty();
            match self.encoder.receive_packet(&mut pkt) {
                Ok(()) => out.push(pkt),
                Err(ff::Error::Other { errno: ff::error::EAGAIN }) => return Ok(out),
                Err(ff::Error::Eof) => return Ok(out),
                Err(e) => return Err(anyhow!("receive_packet: {e}")),
            }
        }
    }
}

fn pixel_bytes(p: Pixel) -> usize {
    // BGRx from PipeWire/Mutter maps to BGRA on the FFmpeg side (alpha is
    // discarded in the BGR → YUV420 conversion). Same story for RGBx → RGBA.
    match p {
        Pixel::BGRA | Pixel::RGBA | Pixel::ARGB | Pixel::ABGR => 4,
        Pixel::BGR24 | Pixel::RGB24 => 3,
        // YUYV422 is packed: Y0 U Y1 V — 2 bytes per pixel column-wise.
        Pixel::YUYV422 => 2,
        Pixel::YUV420P => 1,
        _ => 4,
    }
}
