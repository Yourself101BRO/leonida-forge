//! YUV 4:2:0 to RGBA conversion, with no window, device or GPU.
//!
//! The colour maths lives here rather than in the window so it can be tested
//! against synthetic planes and measured on its own. Limited range BT.601 is
//! the matrix the payloads store; integer coefficients keep the conversion off
//! the float units and resolve chroma once per 2×2 group.

use lforge_bink2::VideoFrame;

/// Default number of row bands the conversion is split into.
///
/// The conversion is memory bound well before it is arithmetic bound, so a few
/// bands saturate the memory bus and more only add thread starts.
pub const DEFAULT_THREADS: usize = 6;

/// Bytes one converted frame occupies.
pub fn rgba_len(width: u32, height: u32) -> usize {
    width as usize * height as usize * 4
}

/// Converts a frame into `out` across the default number of bands.
pub fn frame_to_rgba(frame: &VideoFrame, out: &mut Vec<u8>) -> Option<(u32, u32)> {
    frame_to_rgba_with(frame, out, DEFAULT_THREADS)
}

/// Converts a frame into `out`, split into `threads` bands of rows.
///
/// Every plane is validated against the frame size once, up front, so the row
/// loop needs no checks: a plane shorter than its stride and height is refused
/// rather than read past. Padding beyond the width is ignored. A payload with
/// an alpha plane keeps it; one without gets an opaque alpha.
#[allow(clippy::uninit_vec)] // the length is set before the write, which fills it
pub fn frame_to_rgba_with(
    frame: &VideoFrame,
    out: &mut Vec<u8>,
    threads: usize,
) -> Option<(u32, u32)> {
    let width = frame.width() as usize;
    let height = frame.height() as usize;
    let planes = frame.planes();
    if planes.len() < 3 || width == 0 || height == 0 {
        return None;
    }
    let (luma, chroma_u, chroma_v) = (&planes[0], &planes[1], &planes[2]);
    let alpha = planes.get(3);
    let chroma_width = width.div_ceil(2);
    let chroma_height = height.div_ceil(2);
    if luma.stride < width || luma.data.len() < luma.stride * height {
        return None;
    }
    for plane in [chroma_u, chroma_v] {
        if plane.stride < chroma_width || plane.data.len() < plane.stride * chroma_height {
            return None;
        }
    }
    if let Some(alpha) = alpha
        && (alpha.stride < width || alpha.data.len() < alpha.stride * height)
    {
        return None;
    }

    // Every byte below is written before the buffer is read, so the frame is
    // only given a length, never zero filled: a memset of 33 MiB at 4K would be
    // milliseconds on the critical path.
    out.clear();
    let len = rgba_len(width as u32, height as u32);
    out.reserve(len);
    // SAFETY: the band loop fills `out` completely, each band covering a
    // disjoint run of whole rows whose bytes are all assigned.
    unsafe { out.set_len(len) };

    let stride = width * 4;
    let band = height.div_ceil(threads.max(1)).max(1);
    if band >= height {
        convert_band_from(frame, out, 0);
        return Some((width as u32, height as u32));
    }
    let mut start = 0usize;
    std::thread::scope(|scope| {
        for rows in out.chunks_mut(band * stride) {
            let count = rows.len() / stride;
            let frame = &*frame;
            scope.spawn(move || convert_band_from(frame, rows, start));
            start += count;
        }
    });
    Some((width as u32, height as u32))
}

/// Converts the rows held by `out`, whose first row is `start` in the frame.
fn convert_band_from(frame: &VideoFrame, out: &mut [u8], start: usize) {
    let width = frame.width() as usize;
    let planes = frame.planes();
    let (luma, chroma_u, chroma_v) = (&planes[0], &planes[1], &planes[2]);
    let alpha = planes.get(3);
    let stride = width * 4;
    for (local, output) in out.chunks_mut(stride).enumerate() {
        let row = start + local;
        let luma_row = &luma.data[row * luma.stride..row * luma.stride + width];
        let chroma_row = row / 2;
        for group in 0..width.div_ceil(2) {
            let u = i32::from(chroma_u.data[chroma_row * chroma_u.stride + group]) - 128;
            let v = i32::from(chroma_v.data[chroma_row * chroma_v.stride + group]) - 128;
            let red = 409 * v;
            let green = -100 * u - 208 * v;
            let blue = 516 * u;
            for half in 0..2 {
                let column = group * 2 + half;
                if column >= width {
                    break;
                }
                let y = 298 * (i32::from(luma_row[column]) - 16);
                let at = column * 4;
                output[at] = clamp((y + red + 128) >> 8);
                output[at + 1] = clamp((y + green + 128) >> 8);
                output[at + 2] = clamp((y + blue + 128) >> 8);
                output[at + 3] = alpha.map_or(255, |plane| plane.data[row * plane.stride + column]);
            }
        }
    }
}

fn clamp(value: i32) -> u8 {
    value.clamp(0, 255) as u8
}

#[cfg(test)]
mod tests {
    use super::*;
    use lforge_bink2::Plane;

    fn plane(_width: usize, height: usize, stride: usize, value: u8) -> Plane {
        Plane {
            rows: height,
            stride,
            data: vec![value; stride * height],
        }
    }

    fn frame(width: u32, height: u32, y: u8, u: u8, v: u8) -> VideoFrame {
        let luma_w = width as usize;
        let chroma_w = luma_w.div_ceil(2);
        let chroma_h = (height as usize).div_ceil(2);
        VideoFrame::from_planes(
            width,
            height,
            vec![
                plane(luma_w, height as usize, luma_w, y),
                plane(chroma_w, chroma_h, chroma_w, u),
                plane(chroma_w, chroma_h, chroma_w, v),
            ],
        )
        .expect("frame")
    }

    #[test]
    fn limited_range_reference_colours_convert() {
        // BT.601 limited range: black is Y=16, white Y=235, neutral chroma 128.
        let mut out = Vec::new();
        assert_eq!(
            frame_to_rgba(&frame(2, 2, 16, 128, 128), &mut out),
            Some((2, 2))
        );
        assert_eq!(&out[..4], &[0, 0, 0, 255]);
        frame_to_rgba(&frame(2, 2, 235, 128, 128), &mut out);
        assert_eq!(&out[..4], &[255, 255, 255, 255]);
        // Blue: U above centre lifts the blue channel alone. Limited range
        // chroma cannot reach 255 on black; 516 * 112 >> 8 is 226.
        frame_to_rgba(&frame(2, 2, 16, 240, 128), &mut out);
        assert!(out[0] < 8 && out[1] < 8, "red and green stay dark");
        assert!((out[2] as i32 - 226).abs() <= 1, "blue is {}", out[2]);
        // Red: V above centre lifts red; 409 * 112 >> 8 is 179.
        frame_to_rgba(&frame(2, 2, 16, 128, 240), &mut out);
        assert!((out[0] as i32 - 179).abs() <= 1, "red is {}", out[0]);
        assert!(out[1] < 16 && out[2] < 16);
    }

    #[test]
    fn odd_dimensions_keep_every_pixel() {
        let mut out = Vec::new();
        assert_eq!(
            frame_to_rgba(&frame(5, 3, 235, 128, 128), &mut out),
            Some((5, 3))
        );
        assert_eq!(out.len(), 5 * 3 * 4);
        for pixel in out.chunks(4) {
            assert_eq!(pixel, &[255, 255, 255, 255]);
        }
    }

    #[test]
    fn padding_beyond_the_width_is_ignored() {
        let source = frame(4, 2, 16, 128, 128);
        let mut planes: Vec<Plane> = source.planes().to_vec();
        // Black pixels inside the width, white padding past it: the padding must
        // not reach the output.
        planes[0].stride = 6;
        planes[0].data = vec![16, 16, 16, 16, 235, 235, 16, 16, 16, 16, 235, 235];
        let padded = VideoFrame::from_planes(4, 2, planes).expect("frame");
        let mut out = Vec::new();
        frame_to_rgba(&padded, &mut out);
        for pixel in out.chunks(4) {
            assert_eq!(pixel, &[0, 0, 0, 255], "the padding is not read");
        }
    }

    #[test]
    fn short_planes_are_refused() {
        let source = frame(4, 4, 16, 128, 128);
        let mut planes: Vec<Plane> = source.planes().to_vec();
        planes[0].data.truncate(8);
        let broken = VideoFrame::from_planes(4, 4, planes).expect("frame");
        let mut out = Vec::new();
        assert_eq!(frame_to_rgba(&broken, &mut out), None);
    }

    #[test]
    fn an_alpha_plane_is_kept_and_a_missing_one_is_opaque() {
        let source = frame(2, 2, 235, 128, 128);
        let mut planes: Vec<Plane> = source.planes().to_vec();
        planes.push(Plane {
            rows: 2,
            stride: 2,
            data: vec![0, 64, 128, 200],
        });
        let with_alpha = VideoFrame::from_planes(2, 2, planes).expect("frame");
        let mut out = Vec::new();
        frame_to_rgba(&with_alpha, &mut out);
        assert_eq!(out[3], 0);
        assert_eq!(out[7], 64);
        assert_eq!(out[11], 128);
        assert_eq!(out[15], 200);
        frame_to_rgba(&source, &mut out);
        assert_eq!(out[3], 255);
    }

    #[test]
    fn a_smaller_frame_reuses_a_larger_buffer_exactly() {
        let mut out = Vec::new();
        frame_to_rgba_with(&frame(8, 8, 235, 128, 128), &mut out, 3).expect("converted");
        assert_eq!(out.len(), 8 * 8 * 4);
        frame_to_rgba_with(&frame(2, 2, 16, 128, 128), &mut out, 3).expect("converted");
        assert_eq!(out.len(), 2 * 2 * 4);
        assert_eq!(&out[..4], &[0, 0, 0, 255]);
    }

    #[test]
    fn bands_convert_the_same_rows_as_one_thread() {
        let source = frame(7, 5, 180, 90, 200);
        let mut serial = Vec::new();
        let mut banded = Vec::new();
        frame_to_rgba_with(&source, &mut serial, 1);
        for threads in [2usize, 3, 4, 8, 16] {
            frame_to_rgba_with(&source, &mut banded, threads);
            assert_eq!(serial, banded, "{threads} bands differ");
        }
    }
}
