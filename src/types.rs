//! Shared message types that cross threads. Designed to be cheap to send
//! through `crossbeam_channel`: pointers and timestamps, never owned data
//! beyond what's needed.

use std::os::fd::OwnedFd;

/// A captured raw video frame (BGRx in our happy path). v1 owns the bytes
/// outright — a one-frame copy out of the PipeWire buffer is far cheaper
/// than the swscale conversion that follows, and it sidesteps DMA-BUF /
/// memfd lifetime tracking through the channel. The zero-copy path is a
/// v1.1 optimization.
pub struct FrameMsg {
    pub bytes: Vec<u8>,
    pub stride: usize,
    pub width: u32,
    pub height: u32,
    pub pts_ns: i64,
}

/// One interleaved audio chunk (F32 LE), already sized to whatever the
/// PipeWire buffer delivered.
pub struct AudioMsg {
    pub samples: Vec<f32>,
    /// Capture-side timestamp (`CLOCK_MONOTONIC` ns) for the first sample
    /// in `samples`.
    pub pts_ns: i64,
    pub rate: u32,
    pub channels: u16,
}

/// One encoded packet ready for the muxer, paired with which stream it
/// belongs to.
pub struct PacketMsg {
    pub packet: ffmpeg_next::Packet,
    pub stream: StreamKind,
}

#[derive(Debug, Copy, Clone, PartialEq, Eq)]
pub enum StreamKind {
    Video,
    Audio,
}

/// Output of the portal handshake. The encoder/PipeWire threads start
/// once this is in hand.
pub struct PortalHandle {
    pub pw_fd: OwnedFd,
    pub node_id: u32,
}
