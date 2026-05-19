use anyhow::{Context as _, Result};
use ffmpeg_next as ff;
use ff::format::Pixel;
use ff::software::scaling::{Context as SwsContext, flag::Flags as SwsFlags};
use ff::util::frame::video::Video;
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use v4l::buffer::Type as BufferType;
use v4l::io::mmap::Stream as MmapStream;
use v4l::io::traits::CaptureStream;
use v4l::video::Capture;
use v4l::{Device, FourCC};

use crate::shutdown::Shutdown;
use crate::types::FrameMsg;
use crossbeam_channel::Sender;

/// One BGRA camera frame, packed (stride == width * 4). Shared via `Arc`
/// across the camera/encoder thread boundary.
pub struct CameraFrame {
    pub bytes: Vec<u8>,
    pub width: u32,
    pub height: u32,
    pub stride: usize,
}

/// Latest-frame mailbox. Camera thread writes; encoder thread reads.
#[derive(Default)]
pub struct CameraSlot {
    inner: Mutex<Option<Arc<CameraFrame>>>,
}

impl CameraSlot {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn snapshot(&self) -> Option<Arc<CameraFrame>> {
        self.inner.lock().ok().and_then(|g| g.clone())
    }

    fn store(&self, frame: CameraFrame) {
        if let Ok(mut g) = self.inner.lock() {
            *g = Some(Arc::new(frame));
        }
    }
}

/// Capture-side resolution. The Elgato 4K X delivers YUYV at this size; we
/// downscale to the target via libswscale. Capturing at 1080p (vs say
/// 1280×720) is a quality choice — gives swscale more pixels to work with
/// when the user picks a small PIP, and the Z6 II's clean HDMI is 1080p
/// anyway.
const CAPTURE_W: u32 = 1920;
const CAPTURE_H: u32 = 1080;

/// Native camera resolution exposed to callers that want full-rate camera
/// recording (e.g. the F7 camera-only session).
pub const NATIVE_W: u32 = CAPTURE_W;
pub const NATIVE_H: u32 = CAPTURE_H;

/// Run the camera capture loop on this thread. Polls shutdown each frame.
pub fn run(
    device_path: &Path,
    target_w: u32,
    target_h: u32,
    slot: Arc<CameraSlot>,
    shutdown: Shutdown,
) -> Result<()> {
    let dev = Device::with_path(device_path)
        .with_context(|| format!("opening V4L2 device {device_path:?}"))?;

    // Negotiate YUYV at our capture size.
    let mut fmt = dev.format().context("getting current V4L2 format")?;
    fmt.width = CAPTURE_W;
    fmt.height = CAPTURE_H;
    fmt.fourcc = FourCC::new(b"YUYV");
    let actual = dev
        .set_format(&fmt)
        .context("setting V4L2 format to YUYV 1920x1080")?;
    if actual.fourcc != FourCC::new(b"YUYV") {
        anyhow::bail!(
            "device refused YUYV (got {:?}); v2 only supports YUYV from /dev/video0",
            actual.fourcc
        );
    }
    tracing::info!(
        device = ?device_path,
        width = actual.width,
        height = actual.height,
        fourcc = ?actual.fourcc,
        "v4l format negotiated"
    );

    let mut stream = MmapStream::with_buffers(&dev, BufferType::VideoCapture, 4)
        .context("creating V4L2 mmap stream (4 buffers)")?;

    let mut sws = SwsContext::get(
        Pixel::YUYV422,
        actual.width,
        actual.height,
        Pixel::BGRA,
        target_w,
        target_h,
        SwsFlags::BILINEAR,
    )
    .context("creating YUYV→BGRA scaler")?;

    let yuyv_src_stride = (actual.width * 2) as usize;
    let mut yuyv_frame = Video::new(Pixel::YUYV422, actual.width, actual.height);
    let yuyv_dst_stride = yuyv_frame.stride(0);
    let bytes_per_row = (actual.width as usize) * 2;
    let mut bgra_frame = Video::new(Pixel::BGRA, target_w, target_h);
    let packed_stride = (target_w as usize) * 4;

    loop {
        if shutdown.is_cancelled() {
            tracing::info!("camera: shutdown signaled, exiting");
            return Ok(());
        }
        // `stream.next()` blocks. We need to poll shutdown between frames,
        // which on a 60-fps camera is at most ~16ms — acceptable for v2.
        let (buf, _meta) = stream.next().context("V4L2 next frame")?;

        // Copy YUYV into an AVFrame plane honoring its (possibly padded)
        // stride. FFmpeg's allocator may align stride to 32 bytes.
        let plane = yuyv_frame.data_mut(0);
        for y in 0..actual.height as usize {
            let s_off = y * yuyv_src_stride;
            let d_off = y * yuyv_dst_stride;
            plane[d_off..d_off + bytes_per_row]
                .copy_from_slice(&buf[s_off..s_off + bytes_per_row]);
        }

        sws.run(&yuyv_frame, &mut bgra_frame)
            .context("YUYV→BGRA swscale")?;

        // Pack the BGRA AVFrame into a contiguous Vec at packed_stride.
        let bgra_data = bgra_frame.data(0);
        let bgra_stride = bgra_frame.stride(0);
        let mut bytes = Vec::with_capacity(packed_stride * target_h as usize);
        for y in 0..target_h as usize {
            let src_off = y * bgra_stride;
            bytes.extend_from_slice(&bgra_data[src_off..src_off + packed_stride]);
        }

        slot.store(CameraFrame {
            bytes,
            width: target_w,
            height: target_h,
            stride: packed_stride,
        });

        // Yield a tiny bit so this thread doesn't completely starve other
        // V4L2 consumers on this machine.
        std::thread::sleep(Duration::from_micros(100));
    }
}

/// Camera-only capture path: pushes raw YUYV frames into the encoder
/// channel. **No BGRA roundtrip** — the encoder swscales YUYV→YUV420P
/// directly, preserving more chroma information and saving a conversion
/// pass. Used by the F7 camera-only session at native 1920×1080@60.
pub fn run_to_channel(
    device_path: &Path,
    frame_tx: Sender<FrameMsg>,
    shutdown: Shutdown,
    epoch_ns: i64,
) -> Result<()> {
    let dev = Device::with_path(device_path)
        .with_context(|| format!("opening V4L2 device {device_path:?}"))?;

    let mut fmt = dev.format().context("getting current V4L2 format")?;
    fmt.width = CAPTURE_W;
    fmt.height = CAPTURE_H;
    fmt.fourcc = FourCC::new(b"YUYV");
    let actual = dev
        .set_format(&fmt)
        .context("setting V4L2 format to YUYV 1920x1080")?;
    if actual.fourcc != FourCC::new(b"YUYV") {
        anyhow::bail!(
            "device refused YUYV (got {:?}); camera-only mode needs YUYV",
            actual.fourcc
        );
    }
    tracing::info!(
        device = ?device_path,
        width = actual.width,
        height = actual.height,
        "v4l camera-only stream up (raw YUYV → encoder)"
    );

    let mut stream = MmapStream::with_buffers(&dev, BufferType::VideoCapture, 4)
        .context("creating V4L2 mmap stream (4 buffers)")?;

    let yuyv_stride = (actual.width * 2) as usize;
    let frame_bytes = yuyv_stride * actual.height as usize;

    loop {
        if shutdown.is_cancelled() {
            tracing::info!("camera-only: shutdown signaled, exiting");
            return Ok(());
        }
        let (buf, _meta) = stream.next().context("V4L2 next frame")?;
        if buf.len() < frame_bytes {
            // Elgato emits 0-byte frames during HDMI sync; ignore them.
            continue;
        }
        let bytes = buf[..frame_bytes].to_vec();
        let now_ns = monotonic_ns();
        let _ = frame_tx.try_send(FrameMsg {
            bytes,
            stride: yuyv_stride,
            width: actual.width,
            height: actual.height,
            pts_ns: now_ns - epoch_ns,
        });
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
