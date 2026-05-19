//! Pure PTS reconciliation.
//!
//! PipeWire video and audio buffers both timestamp on `CLOCK_MONOTONIC` in
//! nanoseconds. The muxer wants both streams in the same PTS space starting
//! from zero at the first video frame. These helpers do that arithmetic
//! without any I/O so the logic is fully unit-testable.

/// PTS (ns) for a video frame whose capture-side wall-clock timestamp is
/// `buffer_ns`, given that the recording's first video frame landed at
/// `video_t0_ns`.
///
/// Returns `0` for the first frame; later frames return increasing positive
/// values. Wraps via `wrapping_sub` so that a clock-skew curiosity can't panic
/// the encoder thread; a negative result would only appear if the kernel
/// monotonic clock went backwards.
#[inline]
pub fn video_pts_ns(buffer_ns: u64, video_t0_ns: u64) -> i64 {
    (buffer_ns as i64).wrapping_sub(video_t0_ns as i64)
}

/// PTS (ns) for sample `sample_offset` inside an audio buffer whose first
/// sample lands at `buffer_ns` (capture-side wall-clock), with the recording
/// starting at `video_t0_ns`. Audio runs in the same PTS space as video; the
/// first audio sample of the recording may be slightly negative or positive
/// depending on which stream produced its first buffer first — the muxer
/// handles small offsets via edit lists.
#[inline]
pub fn audio_pts_ns(
    buffer_ns: u64,
    sample_offset: u64,
    sample_rate: u32,
    video_t0_ns: u64,
) -> i64 {
    let buffer_base = (buffer_ns as i64).wrapping_sub(video_t0_ns as i64);
    let sample_ns = (sample_offset as i128 * 1_000_000_000) / (sample_rate as i128);
    buffer_base + sample_ns as i64
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    #[test]
    fn first_video_frame_is_zero() {
        assert_eq!(video_pts_ns(1_000_000_000, 1_000_000_000), 0);
    }

    #[test]
    fn one_second_of_video() {
        let t0 = 5_000_000_000u64;
        assert_eq!(video_pts_ns(t0 + 1_000_000_000, t0), 1_000_000_000);
    }

    #[test]
    fn first_audio_sample_aligned_with_video_start() {
        let t0 = 5_000_000_000u64;
        assert_eq!(audio_pts_ns(t0, 0, 48_000, t0), 0);
    }

    #[test]
    fn audio_one_full_second_of_samples() {
        let t0 = 5_000_000_000u64;
        // sample_offset = rate means we've consumed exactly one second
        assert_eq!(audio_pts_ns(t0, 48_000, 48_000, t0), 1_000_000_000);
    }

    #[test]
    fn audio_buffer_starting_after_video() {
        let t0 = 5_000_000_000u64;
        let buffer_ns = t0 + 250_000_000; // 250ms after video start
        // first sample at +250ms
        assert_eq!(audio_pts_ns(buffer_ns, 0, 48_000, t0), 250_000_000);
        // halfway through 1024-sample buffer
        let mid_ns = (512i128 * 1_000_000_000 / 48_000) as i64;
        assert_eq!(audio_pts_ns(buffer_ns, 512, 48_000, t0), 250_000_000 + mid_ns);
    }

    #[test]
    fn audio_negative_pts_when_audio_arrives_before_video() {
        let t0 = 5_000_000_000u64;
        let buffer_ns = t0 - 10_000_000; // 10ms before video t0
        assert_eq!(audio_pts_ns(buffer_ns, 0, 48_000, t0), -10_000_000);
    }

    #[test]
    fn high_sample_rate_no_overflow() {
        // 192 kHz, 30-minute recording: sample_offset ~= 3.46e8
        let t0 = 0u64;
        let pts = audio_pts_ns(t0, 192_000 * 30 * 60, 192_000, t0);
        assert_eq!(pts, 30 * 60 * 1_000_000_000);
    }

    proptest! {
        #[test]
        fn video_pts_monotonic(
            t0 in 0u64..u64::MAX / 4,
            d1 in 0u64..1_000_000_000u64 * 60 * 60,
            d2 in 0u64..1_000_000_000u64 * 60 * 60,
        ) {
            let (a, b) = if d1 < d2 { (d1, d2) } else { (d2, d1) };
            let pa = video_pts_ns(t0 + a, t0);
            let pb = video_pts_ns(t0 + b, t0);
            prop_assert!(pa <= pb);
        }

        #[test]
        fn audio_pts_monotonic_within_buffer(
            t0 in 0u64..u64::MAX / 4,
            buf_off in 0u64..1_000_000_000u64 * 60 * 60,
            rate in 8_000u32..192_001,
            s1 in 0u64..1_000_000u64,
            s2 in 0u64..1_000_000u64,
        ) {
            let buffer_ns = t0 + buf_off;
            let (sa, sb) = if s1 < s2 { (s1, s2) } else { (s2, s1) };
            let pa = audio_pts_ns(buffer_ns, sa, rate, t0);
            let pb = audio_pts_ns(buffer_ns, sb, rate, t0);
            prop_assert!(pa <= pb);
        }

        #[test]
        fn audio_first_sample_matches_buffer_offset(
            t0 in 0u64..u64::MAX / 4,
            buf_off in 0u64..1_000_000_000u64 * 60 * 60,
            rate in 8_000u32..192_001,
        ) {
            let buffer_ns = t0 + buf_off;
            let pts = audio_pts_ns(buffer_ns, 0, rate, t0);
            prop_assert_eq!(pts, buf_off as i64);
        }
    }
}
