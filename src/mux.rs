//! MP4 muxer with faststart. Owns one `AVFormatContext`, two streams
//! (video first, then audio), and writes packets in PTS-interleaved order.
//!
//! Designed to be driven from a single muxer thread; the public methods
//! are not `Send + Sync`. The thread loop pulls `PacketMsg`s from the
//! encoder-output channels and calls [`Muxer::write_packet`] for each.

use anyhow::{Context as _, Result, anyhow};
use ffmpeg_next as ff;
use ff::format::context::Output;
use ff::{Dictionary, Packet, Rational};
use std::path::Path;

use crate::types::StreamKind;

pub struct Muxer {
    output: Output,
    video_index: usize,
    audio_index: usize,
    video_stream_tb: Rational,
    audio_stream_tb: Rational,
    enc_video_tb: Rational,
    enc_audio_tb: Rational,
    closed: bool,
}

pub struct StreamInit<'a> {
    pub video_encoder: &'a ff::codec::encoder::video::Encoder,
    pub video_time_base: Rational,
    pub audio_encoder: &'a ff::codec::encoder::audio::Encoder,
    pub audio_time_base: Rational,
}

impl Muxer {
    pub fn create(path: &Path, init: StreamInit<'_>) -> Result<Self> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).context("creating output dir")?;
        }
        let mut output = ff::format::output(&path).context("opening mp4 output")?;

        let video_index;
        let audio_index;
        {
            let mut v = output.add_stream(init.video_encoder.codec()).context("adding video stream")?;
            v.set_parameters(init.video_encoder);
            v.set_time_base(init.video_time_base);
            video_index = v.index();
        }
        {
            let mut a = output.add_stream(init.audio_encoder.codec()).context("adding audio stream")?;
            a.set_parameters(init.audio_encoder);
            a.set_time_base(init.audio_time_base);
            audio_index = a.index();
        }

        let mut mp4_opts = Dictionary::new();
        mp4_opts.set("movflags", "+faststart");
        output.write_header_with(mp4_opts).context("writing mp4 header")?;

        // MP4 muxer rewrites stream time_base in write_header; re-read now.
        let video_stream_tb = output
            .stream(video_index)
            .ok_or_else(|| anyhow!("video stream missing after write_header"))?
            .time_base();
        let audio_stream_tb = output
            .stream(audio_index)
            .ok_or_else(|| anyhow!("audio stream missing after write_header"))?
            .time_base();

        Ok(Self {
            output,
            video_index,
            audio_index,
            video_stream_tb,
            audio_stream_tb,
            enc_video_tb: init.video_time_base,
            enc_audio_tb: init.audio_time_base,
            closed: false,
        })
    }

    pub fn write_packet(&mut self, mut packet: Packet, kind: StreamKind) -> Result<()> {
        let (idx, src_tb, dst_tb) = match kind {
            StreamKind::Video => (self.video_index, self.enc_video_tb, self.video_stream_tb),
            StreamKind::Audio => (self.audio_index, self.enc_audio_tb, self.audio_stream_tb),
        };
        packet.set_stream(idx);
        packet.rescale_ts(src_tb, dst_tb);
        packet.write_interleaved(&mut self.output).context("write_interleaved")?;
        Ok(())
    }

    pub fn finalize(&mut self) -> Result<()> {
        if self.closed {
            return Ok(());
        }
        self.output.write_trailer().context("write_trailer")?;
        self.closed = true;
        Ok(())
    }
}

impl Drop for Muxer {
    fn drop(&mut self) {
        if !self.closed {
            // Best-effort: write trailer if the user forgot. If this fails the
            // file is corrupt; nothing more we can do from Drop.
            let _ = self.output.write_trailer();
        }
    }
}
