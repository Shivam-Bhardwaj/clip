//! Camera capture (HDMI capture card → V4L2 → BGRA frames).
//!
//! Producer/consumer pattern with a single-frame mailbox: the camera
//! thread overwrites the latest frame in a `Mutex<Option<Arc<CameraFrame>>>`;
//! the encoder thread reads-and-clones the `Arc` per screen frame. No
//! channel backpressure — slow consumers just see older camera frames.

mod capture;

pub use capture::{CameraFrame, CameraSlot, NATIVE_H, NATIVE_W, run, run_to_channel};
