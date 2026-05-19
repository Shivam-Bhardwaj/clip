//! AAC audio encoder using FFmpeg's native `aac` codec (`libfdk_aac` is
//! not in Ubuntu's ffmpeg build and is GPL-incompatible anyway).
//!
//! Accepts interleaved F32 samples; FFmpeg's aac wants planar float
//! (`FLTP`) so we deinterleave inside the encoder.

use anyhow::{Context as _, Result, anyhow};
use ffmpeg_next as ff;
use ff::codec::encoder;
use ff::format::Sample;
use ff::format::sample::Type as SampleType;
use ff::util::frame::audio::Audio;
use ff::{ChannelLayout, Packet, Rational};

pub struct AudioEncoder {
    encoder: ff::codec::encoder::audio::Encoder,
    sample_rate: u32,
    channels: u16,
    frame_size: usize,
    pending: Vec<f32>,
    pts_ticks: i64,
}

impl AudioEncoder {
    pub fn new(sample_rate: u32, channels: u16, bitrate_kbps: u32, global_header: bool) -> Result<Self> {
        let codec = encoder::find_by_name("aac")
            .ok_or_else(|| anyhow!("aac encoder not found"))?;
        let mut enc = ff::codec::context::Context::new_with_codec(codec)
            .encoder()
            .audio()
            .context("creating audio encoder context")?;

        enc.set_rate(sample_rate as i32);
        enc.set_format(Sample::F32(SampleType::Planar));
        enc.set_channel_layout(match channels {
            1 => ChannelLayout::MONO,
            2 => ChannelLayout::STEREO,
            n => return Err(anyhow!("unsupported channel count: {n}")),
        });
        enc.set_bit_rate((bitrate_kbps as usize) * 1000);
        enc.set_time_base(Rational::new(1, sample_rate as i32));
        if global_header {
            enc.set_flags(ff::codec::flag::Flags::GLOBAL_HEADER);
        }

        let encoder = enc.open().context("opening aac encoder")?;
        let frame_size = encoder.frame_size() as usize;
        Ok(Self {
            encoder,
            sample_rate,
            channels,
            frame_size: frame_size.max(1024),
            pending: Vec::new(),
            pts_ticks: 0,
        })
    }

    /// Push interleaved F32 samples. Emits packets when enough samples have
    /// accumulated for a full AAC frame (typically 1024 samples per channel).
    pub fn encode(&mut self, samples: &[f32]) -> Result<Vec<Packet>> {
        self.pending.extend_from_slice(samples);
        let interleaved_frame = self.frame_size * self.channels as usize;
        let mut out = Vec::new();
        while self.pending.len() >= interleaved_frame {
            let chunk: Vec<f32> = self.pending.drain(..interleaved_frame).collect();
            let mut frame = Audio::new(
                Sample::F32(SampleType::Planar),
                self.frame_size,
                self.encoder.channel_layout(),
            );
            frame.set_rate(self.sample_rate);
            for c in 0..self.channels as usize {
                let plane = frame.plane_mut::<f32>(c);
                for (i, p) in plane.iter_mut().enumerate() {
                    *p = chunk[i * self.channels as usize + c];
                }
            }
            frame.set_pts(Some(self.pts_ticks));
            self.pts_ticks += self.frame_size as i64;
            self.encoder.send_frame(&frame).context("aac send_frame")?;
            out.extend(self.drain()?);
        }
        Ok(out)
    }

    pub fn flush(&mut self) -> Result<Vec<Packet>> {
        // If we have leftover samples, emit a partial frame by padding zeros.
        if !self.pending.is_empty() {
            let needed = self.frame_size * self.channels as usize - self.pending.len();
            self.pending.extend(std::iter::repeat(0.0).take(needed));
            let _ = self.encode(&[])?; // recurses; pending now exactly one frame
        }
        self.encoder.send_eof().context("aac send_eof")?;
        self.drain()
    }

    pub fn time_base(&self) -> Rational {
        Rational::new(1, self.sample_rate as i32)
    }

    pub fn encoder_ref(&self) -> &ff::codec::encoder::audio::Encoder {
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
                Err(e) => return Err(anyhow!("aac receive_packet: {e}")),
            }
        }
    }
}
