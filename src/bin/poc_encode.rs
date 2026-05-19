// POC2: synthetic test pattern → h264_nvenc → /tmp/poc_encode.mp4
//
// Validates the FFmpeg + NVENC pipeline independent of capture. If this
// produces a valid MP4 that plays in mpv, the encode path for v1 is viable.

use anyhow::{Context, Result, anyhow};
use ffmpeg_next::{self as ff, Dictionary, Rational};
use ff::codec::encoder;
use ff::format::{Pixel, output as format_output};
use ff::util::frame::video::Video;

const OUT_PATH: &str = "/tmp/poc_encode.mp4";
const WIDTH: u32 = 1280;
const HEIGHT: u32 = 720;
const FPS: i32 = 60;
const DURATION_S: u32 = 5;
const BITRATE: usize = 8_000_000;

fn main() -> Result<()> {
    ff::init().context("ffmpeg init failed")?;

    let codec = encoder::find_by_name("h264_nvenc")
        .ok_or_else(|| anyhow!("h264_nvenc encoder not registered in this ffmpeg build"))?;
    println!("found encoder: {} ({})", codec.name(), codec.description());

    let mut output = format_output(&OUT_PATH).context("opening output context")?;
    let global_header = output
        .format()
        .flags()
        .contains(ff::format::Flags::GLOBAL_HEADER);

    let mut enc = ff::codec::context::Context::new_with_codec(codec)
        .encoder()
        .video()
        .context("creating video encoder context")?;
    enc.set_width(WIDTH);
    enc.set_height(HEIGHT);
    enc.set_format(Pixel::YUV420P);
    enc.set_time_base(Rational::new(1, FPS));
    enc.set_frame_rate(Some(Rational::new(FPS, 1)));
    enc.set_bit_rate(BITRATE);
    enc.set_gop(FPS as u32);
    enc.set_max_b_frames(0);
    if global_header {
        enc.set_flags(ff::codec::flag::Flags::GLOBAL_HEADER);
    }

    let mut opts = Dictionary::new();
    opts.set("preset", "p4");
    opts.set("tune", "hq");
    opts.set("rc", "cbr");
    opts.set("profile", "high");
    let opened = enc.open_with(opts).context("opening h264_nvenc")?;

    let stream_index;
    {
        let mut stream = output.add_stream(codec).context("adding video stream")?;
        stream.set_parameters(&opened);
        stream.set_time_base(Rational::new(1, FPS));
        stream_index = stream.index();
    }

    let mut mp4_opts = Dictionary::new();
    mp4_opts.set("movflags", "+faststart");
    output
        .write_header_with(mp4_opts)
        .context("writing mp4 header")?;

    // mp4 muxer rewrites stream time_base in write_header (typically to a
    // higher tick rate). Re-read it now so packet rescaling is correct.
    let stream_tb = output
        .stream(stream_index)
        .ok_or_else(|| anyhow!("stream disappeared after write_header"))?
        .time_base();

    let total_frames = (FPS as u32) * DURATION_S;
    let enc_tb = Rational::new(1, FPS);
    let mut frame = Video::new(Pixel::YUV420P, WIDTH, HEIGHT);

    let mut encoder = opened;
    for i in 0..total_frames {
        fill_test_pattern(&mut frame, i, WIDTH, HEIGHT);
        frame.set_pts(Some(i as i64));
        encoder.send_frame(&frame).context("send_frame")?;
        drain(&mut encoder, &mut output, enc_tb, stream_tb, stream_index)?;
    }
    encoder.send_eof().context("send_eof")?;
    drain(&mut encoder, &mut output, enc_tb, stream_tb, stream_index)?;

    output.write_trailer().context("write_trailer")?;
    println!(
        "wrote {} ({} frames @ {}x{} @ {} fps, {} kbps)",
        OUT_PATH,
        total_frames,
        WIDTH,
        HEIGHT,
        FPS,
        BITRATE / 1000
    );
    Ok(())
}

fn drain(
    encoder: &mut ff::codec::encoder::video::Encoder,
    output: &mut ff::format::context::Output,
    enc_tb: Rational,
    stream_tb: Rational,
    stream_index: usize,
) -> Result<()> {
    let mut packet = ff::Packet::empty();
    loop {
        match encoder.receive_packet(&mut packet) {
            Ok(()) => {
                packet.set_stream(stream_index);
                packet.rescale_ts(enc_tb, stream_tb);
                packet
                    .write_interleaved(output)
                    .context("write_interleaved")?;
            }
            Err(ff::Error::Other { errno: ff::error::EAGAIN }) => return Ok(()),
            Err(ff::Error::Eof) => return Ok(()),
            Err(e) => return Err(anyhow!("receive_packet: {e}")),
        }
    }
}

fn fill_test_pattern(frame: &mut Video, t: u32, w: u32, h: u32) {
    let phase = t as i32;
    {
        let stride = frame.stride(0);
        let plane = frame.data_mut(0);
        for y in 0..h {
            let row_off = (y as usize) * stride;
            for x in 0..w {
                let cx = x as i32 - (w as i32) / 2;
                let cy = y as i32 - (h as i32) / 2;
                let r = ((cx * cx + cy * cy) as f32).sqrt() as i32;
                let v = ((r - phase * 4).rem_euclid(64)) * 4;
                plane[row_off + x as usize] = v as u8;
            }
        }
    }
    {
        let stride = frame.stride(1);
        let plane = frame.data_mut(1);
        for y in 0..h / 2 {
            let row_off = (y as usize) * stride;
            for x in 0..w / 2 {
                let v = 128i32 + ((x as i32 + phase) % 64 - 32);
                plane[row_off + x as usize] = v.clamp(0, 255) as u8;
            }
        }
    }
    {
        let stride = frame.stride(2);
        let plane = frame.data_mut(2);
        for y in 0..h / 2 {
            let row_off = (y as usize) * stride;
            for x in 0..w / 2 {
                let v = 128i32 + ((y as i32 + phase) % 64 - 32);
                plane[row_off + x as usize] = v.clamp(0, 255) as u8;
            }
        }
    }
}
