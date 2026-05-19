//! BGRA frame compositing.
//!
//! Paste a BGRA source rectangle onto a BGRA destination at `(dst_x, dst_y)`,
//! clipping when the source overhangs the destination. No alpha blending in
//! v2 — the camera PIP is fully opaque. Alpha-aware paste arrives with v3
//! (AI matting).

/// Composite `src` (a BGRA buffer of `src_w × src_h`, row stride `src_stride`
/// bytes) onto `dst` (a BGRA buffer of `dst_w × dst_h`, row stride
/// `dst_stride` bytes) at top-left position `(dst_x, dst_y)`.
///
/// Negative `dst_x`/`dst_y` clips the top/left of the source.
/// Source extending past the right/bottom edge of the destination is
/// likewise clipped. Wholly off-screen positions are a no-op.
pub fn paste_bgra(
    dst: &mut [u8],
    dst_w: u32,
    dst_h: u32,
    dst_stride: usize,
    src: &[u8],
    src_w: u32,
    src_h: u32,
    src_stride: usize,
    dst_x: i32,
    dst_y: i32,
) {
    // Compute clipped src and dst ranges.
    let (src_x0, dst_x0, copy_w) = clip_axis(dst_x, src_w as i32, dst_w as i32);
    let (src_y0, dst_y0, copy_h) = clip_axis(dst_y, src_h as i32, dst_h as i32);
    if copy_w == 0 || copy_h == 0 {
        return;
    }
    let bytes_per_row = (copy_w as usize) * 4;
    for row in 0..copy_h {
        let s_off = (src_y0 + row) as usize * src_stride + (src_x0 as usize) * 4;
        let d_off = (dst_y0 + row) as usize * dst_stride + (dst_x0 as usize) * 4;
        // Pre-check bounds so a malformed stride/dims combo trips a panic in
        // tests rather than corrupting memory.
        debug_assert!(s_off + bytes_per_row <= src.len(), "src OOB");
        debug_assert!(d_off + bytes_per_row <= dst.len(), "dst OOB");
        dst[d_off..d_off + bytes_per_row]
            .copy_from_slice(&src[s_off..s_off + bytes_per_row]);
    }
}

/// One-axis clipping. Given a destination origin (can be negative), the
/// source length, and the destination length, return `(src_start, dst_start, copy_len)`.
fn clip_axis(dst_origin: i32, src_len: i32, dst_len: i32) -> (i32, i32, i32) {
    if dst_origin >= dst_len || dst_origin + src_len <= 0 {
        return (0, 0, 0);
    }
    let src_start = if dst_origin < 0 { -dst_origin } else { 0 };
    let dst_start = dst_origin.max(0);
    let copy_len = (src_len - src_start).min(dst_len - dst_start);
    (src_start, dst_start, copy_len)
}

/// Compute a default PIP placement: bottom-right corner with a uniform
/// margin. Returned as `(dst_x, dst_y)` in destination pixel coordinates.
pub fn default_position(
    dst_w: u32,
    dst_h: u32,
    pip_w: u32,
    pip_h: u32,
    margin: u32,
) -> (i32, i32) {
    let x = dst_w as i32 - pip_w as i32 - margin as i32;
    let y = dst_h as i32 - pip_h as i32 - margin as i32;
    (x.max(0), y.max(0))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Build a 4×4 BGRA buffer filled with a single color.
    fn fill(w: u32, h: u32, color: [u8; 4]) -> Vec<u8> {
        let mut v = vec![0u8; (w * h * 4) as usize];
        for chunk in v.chunks_mut(4) {
            chunk.copy_from_slice(&color);
        }
        v
    }

    fn pixel(buf: &[u8], stride: usize, x: u32, y: u32) -> [u8; 4] {
        let off = (y as usize) * stride + (x as usize) * 4;
        [buf[off], buf[off + 1], buf[off + 2], buf[off + 3]]
    }

    const BLACK: [u8; 4] = [0, 0, 0, 0xff];
    const RED: [u8; 4] = [0, 0, 0xff, 0xff]; // BGRA: B=0 G=0 R=0xff
    const WHITE: [u8; 4] = [0xff, 0xff, 0xff, 0xff];

    #[test]
    fn full_inside_paste() {
        let mut dst = fill(8, 8, BLACK);
        let src = fill(2, 2, RED);
        paste_bgra(&mut dst, 8, 8, 8 * 4, &src, 2, 2, 2 * 4, 3, 3);
        assert_eq!(pixel(&dst, 8 * 4, 3, 3), RED);
        assert_eq!(pixel(&dst, 8 * 4, 4, 3), RED);
        assert_eq!(pixel(&dst, 8 * 4, 4, 4), RED);
        assert_eq!(pixel(&dst, 8 * 4, 2, 3), BLACK); // just outside
        assert_eq!(pixel(&dst, 8 * 4, 5, 4), BLACK);
    }

    #[test]
    fn top_left_clip() {
        // Source 4x4, dst 8x8, paste at (-1, -2) → only (3x2) visible at (0,0)
        let mut dst = fill(8, 8, BLACK);
        let src = fill(4, 4, RED);
        paste_bgra(&mut dst, 8, 8, 32, &src, 4, 4, 16, -1, -2);
        assert_eq!(pixel(&dst, 32, 0, 0), RED);
        assert_eq!(pixel(&dst, 32, 2, 1), RED);
        assert_eq!(pixel(&dst, 32, 3, 1), BLACK); // outside src
        assert_eq!(pixel(&dst, 32, 0, 2), BLACK);
    }

    #[test]
    fn bottom_right_clip() {
        let mut dst = fill(8, 8, BLACK);
        let src = fill(4, 4, RED);
        paste_bgra(&mut dst, 8, 8, 32, &src, 4, 4, 16, 6, 6);
        assert_eq!(pixel(&dst, 32, 6, 6), RED);
        assert_eq!(pixel(&dst, 32, 7, 7), RED);
        assert_eq!(pixel(&dst, 32, 5, 6), BLACK);
    }

    #[test]
    fn completely_offscreen_is_noop() {
        let mut dst = fill(8, 8, BLACK);
        let src = fill(4, 4, RED);
        paste_bgra(&mut dst, 8, 8, 32, &src, 4, 4, 16, 8, 0);
        for y in 0..8 {
            for x in 0..8 {
                assert_eq!(pixel(&dst, 32, x, y), BLACK, "({x},{y})");
            }
        }
        paste_bgra(&mut dst, 8, 8, 32, &src, 4, 4, 16, -4, 0);
        for y in 0..8 {
            for x in 0..8 {
                assert_eq!(pixel(&dst, 32, x, y), BLACK, "({x},{y})");
            }
        }
    }

    #[test]
    fn exactly_at_edge_is_noop() {
        let mut dst = fill(8, 8, BLACK);
        let src = fill(2, 2, RED);
        paste_bgra(&mut dst, 8, 8, 32, &src, 2, 2, 8, 8, 0); // x == dst_w
        for y in 0..8 {
            for x in 0..8 {
                assert_eq!(pixel(&dst, 32, x, y), BLACK);
            }
        }
    }

    #[test]
    fn full_paste_replaces_dst() {
        let mut dst = fill(2, 2, BLACK);
        let src = fill(2, 2, WHITE);
        paste_bgra(&mut dst, 2, 2, 8, &src, 2, 2, 8, 0, 0);
        for chunk in dst.chunks(4) {
            assert_eq!(chunk, &WHITE);
        }
    }

    #[test]
    fn larger_stride_than_width() {
        // dst is 4 wide but has stride for 8 (padding). Make sure we only
        // touch the first 4 pixels of each row.
        let mut dst = vec![0xab; 8 * 4 * 4]; // 8 stride × 4 rows of 4-byte pixels
        let src = fill(2, 2, RED);
        paste_bgra(&mut dst, 4, 4, 32, &src, 2, 2, 8, 0, 0);
        // First two pixels of first two rows must be RED.
        assert_eq!(pixel(&dst, 32, 0, 0), RED);
        assert_eq!(pixel(&dst, 32, 1, 0), RED);
        assert_eq!(pixel(&dst, 32, 0, 1), RED);
        assert_eq!(pixel(&dst, 32, 1, 1), RED);
        // Padding bytes (beyond width 4) untouched.
        assert_eq!(dst[16], 0xab); // start of pixel x=4, y=0
    }

    #[test]
    fn default_position_bottom_right() {
        assert_eq!(default_position(1920, 1080, 480, 270, 20), (1420, 790));
    }

    #[test]
    fn default_position_clamps_when_pip_larger() {
        // PIP wider than screen → x clamps to 0.
        assert_eq!(default_position(400, 300, 480, 270, 20), (0, 10));
    }
}
