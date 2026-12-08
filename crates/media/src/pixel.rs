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

/// Output size for a source drawn into a canvas of `canvas` physical pixels.
///
/// `s = min(1, Cw / Vw, Ch / Vh)` keeps the aspect ratio and never enlarges:
/// a canvas larger than the picture leaves the picture at its native size and
/// the presentation path scales it up. Rounding is half away from zero and the
/// result is at least one pixel for a non-empty canvas, so a tiny window still
/// produces a valid image.
pub fn canvas_size(width: u32, height: u32, canvas: (u32, u32)) -> (u32, u32) {
    if width == 0 || height == 0 {
        return (0, 0);
    }
    let (canvas_w, canvas_h) = canvas;
    if canvas_w == 0 || canvas_h == 0 {
        return (width, height);
    }
    if canvas_w >= width && canvas_h >= height {
        return (width, height);
    }
    // `canvas_w / width` against `canvas_h / height`, cross multiplied so the
    // binding limit is decided exactly.
    let width_binds =
        u64::from(canvas_w) * u64::from(height) <= u64::from(canvas_h) * u64::from(width);
    if width_binds {
        let scaled =
            (u64::from(height) * u64::from(canvas_w) + u64::from(width) / 2) / u64::from(width);
        let out = u32::try_from(scaled).unwrap_or(1).max(1);
        (canvas_w.max(1), out.min(height))
    } else {
        let scaled =
            (u64::from(width) * u64::from(canvas_h) + u64::from(height) / 2) / u64::from(height);
        let out = u32::try_from(scaled).unwrap_or(1).max(1);
        (out.min(width), canvas_h.max(1))
    }
}

/// Converts a frame into `out` across the default number of bands.
pub fn frame_to_rgba(frame: &VideoFrame, out: &mut Vec<u8>) -> Option<(u32, u32)> {
    frame_to_rgba_with(frame, out, DEFAULT_THREADS)
}

/// Converts a frame into `out` in the byte order GPUI uploads.
///
/// The channel swap happens inside the conversion instead of in a second pass
/// over the output, so presentation does not pay for an extra copy.
pub fn frame_to_bgra(frame: &VideoFrame, out: &mut Vec<u8>) -> Option<(u32, u32)> {
    frame_to_bgra_with(frame, out, DEFAULT_THREADS)
}

pub fn frame_to_bgra_with(
    frame: &VideoFrame,
    out: &mut Vec<u8>,
    threads: usize,
) -> Option<(u32, u32)> {
    frame_to_with(frame, out, threads, Order::Bgra)
}

/// Converts a frame into `out`, split into `threads` bands of rows.
///
/// Every plane is validated against the frame size once, up front, so the row
/// loop needs no checks: a plane shorter than its stride and height is refused
/// rather than read past. Padding beyond the width is ignored. A payload with
/// an alpha plane keeps it; one without gets an opaque alpha.
pub fn frame_to_rgba_with(
    frame: &VideoFrame,
    out: &mut Vec<u8>,
    threads: usize,
) -> Option<(u32, u32)> {
    frame_to_with(frame, out, threads, Order::Rgba)
}

/// The order the four output bytes are written in.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Order {
    Rgba,
    /// Blue and red swapped, which is what GPUI's image upload expects.
    Bgra,
}

impl Order {
    fn write(self, pixel: &mut [u8], color: [u8; 4]) {
        let (first, second, third) = match self {
            Order::Rgba => (color[0], color[1], color[2]),
            Order::Bgra => (color[2], color[1], color[0]),
        };
        pixel[0] = first;
        pixel[1] = second;
        pixel[2] = third;
        pixel[3] = color[3];
    }
}

fn frame_to_with(
    frame: &VideoFrame,
    out: &mut Vec<u8>,
    threads: usize,
    order: Order,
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

    // A `Vec` of length is a `Vec` of initialised bytes, so the buffer is
    // initialised here rather than handed out uninitialised and trusted to be
    // overwritten. The cost is one memset of the output, which canvas-sized
    // output keeps small; correctness of the type does not depend on the loop.
    out.clear();
    out.resize(rgba_len(width as u32, height as u32), 0);

    let stride = width * 4;
    let band = height.div_ceil(threads.max(1)).max(1);
    if band >= height {
        convert_band_from(frame, out, 0, order);
        return Some((width as u32, height as u32));
    }
    let mut start = 0usize;
    std::thread::scope(|scope| {
        for rows in out.chunks_mut(band * stride) {
            let count = rows.len() / stride;
            let frame = &*frame;
            scope.spawn(move || convert_band_from(frame, rows, start, order));
            start += count;
        }
    });
    Some((width as u32, height as u32))
}

/// Converts a frame into `out` at `target` size in one pass.
///
/// When the target matches the source this is the plain conversion; otherwise
/// each output pixel averages the source rectangle it covers, plane by plane,
/// before the colour maths runs. Downscaling the planes rather than the packed
/// RGBA keeps the work proportional to the output, and averaging is a filtered
/// downscale rather than a nearest-neighbour pick.
pub fn frame_to_rgba_scaled(
    frame: &VideoFrame,
    out: &mut Vec<u8>,
    target: (u32, u32),
    threads: usize,
) -> Option<(u32, u32)> {
    frame_to_scaled(frame, out, target, threads, Order::Rgba)
}

/// [`frame_to_rgba_scaled`] in the byte order GPUI uploads.
pub fn frame_to_bgra_scaled(
    frame: &VideoFrame,
    out: &mut Vec<u8>,
    target: (u32, u32),
    threads: usize,
) -> Option<(u32, u32)> {
    frame_to_scaled(frame, out, target, threads, Order::Bgra)
}

fn frame_to_scaled(
    frame: &VideoFrame,
    out: &mut Vec<u8>,
    target: (u32, u32),
    threads: usize,
    order: Order,
) -> Option<(u32, u32)> {
    let (target_w, target_h) = (target.0 as usize, target.1 as usize);
    if target_w == 0 || target_h == 0 {
        return None;
    }
    if target.0 == frame.width() && target.1 == frame.height() {
        return frame_to_with(frame, out, threads, order);
    }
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

    out.clear();
    out.resize(rgba_len(target.0, target.1), 0);

    let stride = target_w * 4;
    let band = target_h.div_ceil(threads.max(1)).max(1);
    let scale = Scale {
        width,
        height,
        target_w,
        target_h,
        order,
    };
    if band >= target_h {
        scale.rows(frame, out, 0);
        return Some(target);
    }
    let mut start = 0usize;
    std::thread::scope(|scope| {
        for rows in out.chunks_mut(band * stride) {
            let count = rows.len() / stride;
            let frame = &*frame;
            scope.spawn(move || scale.rows(frame, rows, start));
            start += count;
        }
    });
    Some(target)
}

#[derive(Clone, Copy)]
struct Scale {
    width: usize,
    height: usize,
    target_w: usize,
    target_h: usize,
    order: Order,
}

impl Scale {
    /// Writes the output rows held by `out`, the first of which is `start`.
    fn rows(&self, frame: &VideoFrame, out: &mut [u8], start: usize) {
        let planes = frame.planes();
        let (luma, chroma_u, chroma_v) = (&planes[0], &planes[1], &planes[2]);
        let alpha = planes.get(3);
        let stride = self.target_w * 4;
        for (local, output) in out.chunks_mut(stride).enumerate() {
            let row = start + local;
            let (y0, y1) = span(row, self.target_h, self.height);
            for (column, pixel) in output.chunks_mut(4).enumerate() {
                let (x0, x1) = span(column, self.target_w, self.width);
                let y = average(luma, x0, x1, y0, y1);
                // A chroma sample covers a 2×2 luma group, so the covered
                // samples are those the luma rectangle touches.
                let (cx0, cx1) = (x0 / 2, (x1 - 1) / 2 + 1);
                let (cy0, cy1) = (y0 / 2, (y1 - 1) / 2 + 1);
                let u = average(chroma_u, cx0, cx1, cy0, cy1);
                let v = average(chroma_v, cx0, cx1, cy0, cy1);
                let color = to_rgba(y as i32, u as i32, v as i32);
                let alpha = match alpha {
                    Some(plane) => average(plane, x0, x1, y0, y1),
                    None => 255,
                };
                self.order
                    .write(pixel, [color[0], color[1], color[2], alpha]);
            }
        }
    }
}

/// Source range `[from, to)` covered by output index `index` of `count`.
fn span(index: usize, count: usize, source: usize) -> (usize, usize) {
    let from = index * source / count;
    let to = ((index + 1) * source).div_ceil(count);
    (from, to.max(from + 1).min(source))
}

/// Mean of the covered rectangle, rounded down.
fn average(plane: &lforge_bink2::Plane, x0: usize, x1: usize, y0: usize, y1: usize) -> u8 {
    let mut sum = 0u64;
    let mut count = 0u64;
    for row in y0..y1 {
        let start = row * plane.stride + x0;
        for byte in &plane.data[start..start + (x1 - x0)] {
            sum += u64::from(*byte);
            count += 1;
        }
    }
    if count == 0 {
        return 0;
    }
    (sum / count) as u8
}

/// Limited range BT.601 to full range RGB for one sample triple.
fn to_rgba(y: i32, u: i32, v: i32) -> [u8; 4] {
    let y = 298 * (y - 16);
    let u = u - 128;
    let v = v - 128;
    [
        clamp((y + 409 * v + 128) >> 8),
        clamp((y - 100 * u - 208 * v + 128) >> 8),
        clamp((y + 516 * u + 128) >> 8),
        255,
    ]
}

/// Converts the rows held by `out`, whose first row is `start` in the frame.
fn convert_band_from(frame: &VideoFrame, out: &mut [u8], start: usize, order: Order) {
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
            let u = i32::from(chroma_u.data[chroma_row * chroma_u.stride + group]);
            let v = i32::from(chroma_v.data[chroma_row * chroma_v.stride + group]);
            for half in 0..2 {
                let column = group * 2 + half;
                if column >= width {
                    break;
                }
                let at = column * 4;
                let mut color = to_rgba(i32::from(luma_row[column]), u, v);
                color[3] = alpha.map_or(255, |plane| plane.data[row * plane.stride + column]);
                order.write(&mut output[at..at + 4], color);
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

    #[test]
    fn bgra_is_rgba_with_red_and_blue_swapped() {
        let source = frame(5, 3, 100, 160, 60);
        let mut rgba = Vec::new();
        let mut bgra = Vec::new();
        frame_to_rgba(&source, &mut rgba).expect("converted");
        frame_to_bgra(&source, &mut bgra).expect("converted");
        assert_eq!(rgba.len(), bgra.len());
        for (rgba, bgra) in rgba.chunks(4).zip(bgra.chunks(4)) {
            assert_eq!(bgra, &[rgba[2], rgba[1], rgba[0], rgba[3]][..]);
        }
        // The scaled path swaps the same way.
        frame_to_rgba_scaled(&source, &mut rgba, (3, 2), 2).expect("converted");
        frame_to_bgra_scaled(&source, &mut bgra, (3, 2), 2).expect("converted");
        assert_eq!(rgba.len(), 3 * 2 * 4);
        for (rgba, bgra) in rgba.chunks(4).zip(bgra.chunks(4)) {
            assert_eq!(bgra, &[rgba[2], rgba[1], rgba[0], rgba[3]][..]);
        }
    }
}
