//! Bink video and Bink audio decoding through an external decoder library.
//!
//! The container is not parsed here: callers supply one packet's bytes, its
//! keyframe flag and the header fields the decoder needs. Handles own the
//! decoder state, so a decoder must stay on the thread that opened it.

use std::ffi::{CStr, c_char, c_int, c_void};
use std::fmt;
use std::ptr::NonNull;

/// Audio capacity of one decode call, in interleaved samples per channel.
const AUDIO_SCRATCH_SAMPLES: usize = 16_384;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Error {
    /// The crate was built without the decoder library.
    Unavailable,
    /// The decoder rejected the stream or a packet.
    Codec(i32),
    /// A decoded frame did not fit the documented limits.
    Malformed(&'static str),
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Error::Unavailable => f.write_str("the Bink decoder library is not available"),
            Error::Codec(code) => write!(f, "decoder error {code}"),
            Error::Malformed(reason) => write!(f, "malformed decoded frame: {reason}"),
        }
    }
}

impl std::error::Error for Error {}

/// Header fields a Bink 2 video decoder needs before the first packet.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct VideoConfig {
    pub width: u32,
    pub height: u32,
    /// The container signature word, which selects the stream revision.
    pub codec_tag: [u8; 4],
    /// The header word at `+0x24`.
    pub extradata: [u8; 4],
    /// Threads the decoder may use; one keeps decoding on the calling thread.
    pub threads: usize,
}

/// Header fields a Bink audio decoder needs before the first packet.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AudioConfig {
    /// Transform variant: discrete cosine when set, real DFT otherwise.
    pub dct: bool,
    pub sample_rate: u32,
    pub channels: u16,
    /// The container signature word, which the decoder reads as extradata.
    pub codec_tag: [u8; 4],
}

/// One decoded plane, packed to its visible width.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct Plane {
    pub rows: usize,
    pub stride: usize,
    pub data: Vec<u8>,
}

/// A decoded YUV 4:2:0 frame with an optional alpha plane.
#[derive(Debug, Default, Clone)]
pub struct VideoFrame {
    width: u32,
    height: u32,
    has_alpha: bool,
    planes: [Plane; 4],
    count: usize,
}

impl VideoFrame {
    /// Builds a frame from already packed planes, which lets a consumer be
    /// tested without a decoder: luma, then the two chroma planes, then alpha.
    pub fn from_planes(width: u32, height: u32, planes: Vec<Plane>) -> Option<Self> {
        if width == 0 || height == 0 || !(3..=4).contains(&planes.len()) {
            return None;
        }
        let mut frame = Self {
            width,
            height,
            has_alpha: planes.len() == 4,
            planes: Default::default(),
            count: planes.len(),
        };
        for (index, plane) in planes.into_iter().enumerate() {
            frame.planes[index] = plane;
        }
        Some(frame)
    }

    pub fn width(&self) -> u32 {
        self.width
    }

    pub fn height(&self) -> u32 {
        self.height
    }

    pub fn has_alpha(&self) -> bool {
        self.has_alpha
    }

    /// Luma, then the two chroma planes, then alpha when present.
    pub fn planes(&self) -> &[Plane] {
        &self.planes[..self.count]
    }
}

/// One decoded audio frame, interleaved.
#[derive(Debug, Default, Clone)]
pub struct AudioFrame {
    pub samples: usize,
    pub channels: usize,
    pub data: Vec<f32>,
}

#[repr(C)]
struct ShimFrame {
    data: [*const u8; 4],
    linesize: [c_int; 4],
    width: c_int,
    height: c_int,
    planes: c_int,
    has_alpha: c_int,
}

mod sys {
    use super::*;

    #[cfg(not(lforge_bink2_stub))]
    unsafe extern "C" {
        pub fn lforge_bink_version() -> *const c_char;
        pub fn lforge_bink_video_open(
            width: c_int,
            height: c_int,
            codec_tag: u32,
            extradata: *const u8,
            extradata_size: c_int,
            threads: c_int,
            out: *mut *mut c_void,
            err: *mut c_char,
            cap: c_int,
        ) -> c_int;
        pub fn lforge_bink_video_close(handle: *mut c_void);
        pub fn lforge_bink_video_send(
            handle: *mut c_void,
            data: *const u8,
            size: c_int,
            keyframe: c_int,
        ) -> c_int;
        pub fn lforge_bink_video_receive(handle: *mut c_void, out: *mut ShimFrame) -> c_int;
        pub fn lforge_bink_audio_open(
            dct: c_int,
            sample_rate: c_int,
            channels: c_int,
            codec_tag: u32,
            extradata: *const u8,
            extradata_size: c_int,
            out: *mut *mut c_void,
            err: *mut c_char,
            cap: c_int,
        ) -> c_int;
        pub fn lforge_bink_audio_close(handle: *mut c_void);
        pub fn lforge_bink_audio_send(handle: *mut c_void, data: *const u8, size: c_int) -> c_int;
        pub fn lforge_bink_audio_receive(
            handle: *mut c_void,
            out: *mut f32,
            capacity: c_int,
        ) -> c_int;
    }

    #[cfg(lforge_bink2_stub)]
    mod stub {
        use super::*;

        pub unsafe fn lforge_bink_version() -> *const c_char {
            c"unavailable".as_ptr()
        }

        #[allow(clippy::too_many_arguments)]
        pub unsafe fn lforge_bink_video_open(
            _: c_int,
            _: c_int,
            _: u32,
            _: *const u8,
            _: c_int,
            _: c_int,
            _: *mut *mut c_void,
            _: *mut c_char,
            _: c_int,
        ) -> c_int {
            -1
        }

        pub unsafe fn lforge_bink_video_close(_: *mut c_void) {}

        pub unsafe fn lforge_bink_video_send(
            _: *mut c_void,
            _: *const u8,
            _: c_int,
            _: c_int,
        ) -> c_int {
            -1
        }

        pub unsafe fn lforge_bink_video_receive(_: *mut c_void, _: *mut ShimFrame) -> c_int {
            -1
        }

        #[allow(clippy::too_many_arguments)]
        pub unsafe fn lforge_bink_audio_open(
            _: c_int,
            _: c_int,
            _: c_int,
            _: u32,
            _: *const u8,
            _: c_int,
            _: *mut *mut c_void,
            _: *mut c_char,
            _: c_int,
        ) -> c_int {
            -1
        }

        pub unsafe fn lforge_bink_audio_close(_: *mut c_void) {}

        pub unsafe fn lforge_bink_audio_send(_: *mut c_void, _: *const u8, _: c_int) -> c_int {
            -1
        }

        pub unsafe fn lforge_bink_audio_receive(_: *mut c_void, _: *mut f32, _: c_int) -> c_int {
            -1
        }
    }

    #[cfg(lforge_bink2_stub)]
    pub use stub::*;
}

const ERROR_CAPACITY: usize = 256;

fn tag(word: [u8; 4]) -> u32 {
    u32::from_le_bytes(word)
}

/// Whether this build carries a decoder library.
pub const fn is_available() -> bool {
    !cfg!(lforge_bink2_stub)
}

/// The decoder library version, for diagnostics.
pub fn version() -> String {
    // SAFETY: the library returns a static, NUL-terminated string.
    let raw = unsafe { sys::lforge_bink_version() };
    if raw.is_null() {
        return String::new();
    }
    // SAFETY: checked non-null above and owned by the library.
    unsafe { CStr::from_ptr(raw) }
        .to_string_lossy()
        .into_owned()
}

fn open_error(ret: c_int, message: &str) -> Error {
    if cfg!(lforge_bink2_stub) {
        return Error::Unavailable;
    }
    let _ = message;
    Error::Codec(ret)
}

/// A Bink 2 video decoder.
pub struct VideoDecoder {
    handle: NonNull<c_void>,
}

impl VideoDecoder {
    pub fn open(config: &VideoConfig) -> Result<Self, Error> {
        let mut handle = std::ptr::null_mut();
        let mut message = [0 as c_char; ERROR_CAPACITY];
        // SAFETY: the pointers are valid for the call and write only into the
        // caller's buffer.
        let ret = unsafe {
            sys::lforge_bink_video_open(
                config.width as c_int,
                config.height as c_int,
                tag(config.codec_tag),
                config.extradata.as_ptr(),
                config.extradata.len() as c_int,
                config.threads.max(1) as c_int,
                &mut handle,
                message.as_mut_ptr(),
                ERROR_CAPACITY as c_int,
            )
        };
        if ret < 0 {
            return Err(open_error(ret, "video"));
        }
        NonNull::new(handle)
            .map(|handle| Self { handle })
            .ok_or(Error::Codec(ret))
    }

    /// Hands one packet to the decoder. `keyframe` must follow the container's
    /// frame index, because the decoder uses it to decide whether a reference
    /// frame is required.
    pub fn send(&mut self, data: &[u8], keyframe: bool) -> Result<(), Error> {
        let size = c_int::try_from(data.len()).map_err(|_| Error::Malformed("packet size"))?;
        // SAFETY: the handle is live and the slice outlives the call.
        let ret = unsafe {
            sys::lforge_bink_video_send(
                self.handle.as_ptr(),
                data.as_ptr(),
                size,
                c_int::from(keyframe),
            )
        };
        if ret < 0 {
            Err(Error::Codec(ret))
        } else {
            Ok(())
        }
    }

    /// Copies the next decoded frame into `out`, or reports that more input is
    /// needed.
    pub fn receive(&mut self, out: &mut VideoFrame) -> Result<bool, Error> {
        let mut frame = ShimFrame {
            data: [std::ptr::null(); 4],
            linesize: [0; 4],
            width: 0,
            height: 0,
            planes: 0,
            has_alpha: 0,
        };
        // SAFETY: the handle is live and `frame` is a valid out-parameter.
        let ret = unsafe { sys::lforge_bink_video_receive(self.handle.as_ptr(), &mut frame) };
        if ret < 0 {
            return Err(Error::Codec(ret));
        }
        if ret == 0 {
            return Ok(false);
        }
        copy_frame(&frame, out)?;
        Ok(true)
    }

    pub fn flush(&mut self) {
        // The decoder carries no delayed frames, so send/receive drains it. Kept
        // for callers that model a decode loop with an explicit flush step.
    }
}

impl Drop for VideoDecoder {
    fn drop(&mut self) {
        // SAFETY: the handle was created by the library and is closed once.
        unsafe { sys::lforge_bink_video_close(self.handle.as_ptr()) };
    }
}

fn copy_frame(source: &ShimFrame, out: &mut VideoFrame) -> Result<(), Error> {
    let width = usize::try_from(source.width).map_err(|_| Error::Malformed("width"))?;
    let height = usize::try_from(source.height).map_err(|_| Error::Malformed("height"))?;
    let count = usize::try_from(source.planes).map_err(|_| Error::Malformed("planes"))?;
    if width == 0 || height == 0 || !(3..=4).contains(&count) {
        return Err(Error::Malformed("plane geometry"));
    }
    out.width = width as u32;
    out.height = height as u32;
    out.has_alpha = source.has_alpha != 0;
    out.count = count;
    for index in 0..count {
        let (rows, stride) = if index == 0 {
            (height, width)
        } else {
            (height.div_ceil(2), width.div_ceil(2))
        };
        let linesize =
            usize::try_from(source.linesize[index]).map_err(|_| Error::Malformed("line size"))?;
        let plane = &mut out.planes[index];
        plane.rows = rows;
        plane.stride = stride;
        plane.data.clear();
        plane.data.reserve(rows * stride);
        let base = source.data[index];
        if base.is_null() {
            return Err(Error::Malformed("missing plane"));
        }
        for row in 0..rows {
            // SAFETY: the plane has `rows` visible rows of `linesize` bytes.
            let slice = unsafe { std::slice::from_raw_parts(base.add(row * linesize), stride) };
            plane.data.extend_from_slice(slice);
        }
    }
    Ok(())
}

/// A Bink audio decoder for one track.
pub struct AudioDecoder {
    handle: NonNull<c_void>,
    channels: usize,
    scratch: Vec<f32>,
}

impl AudioDecoder {
    pub fn open(config: &AudioConfig) -> Result<Self, Error> {
        let mut handle = std::ptr::null_mut();
        let mut message = [0 as c_char; ERROR_CAPACITY];
        // SAFETY: as for the video decoder; the tag doubles as extradata.
        let ret = unsafe {
            sys::lforge_bink_audio_open(
                c_int::from(config.dct),
                config.sample_rate as c_int,
                c_int::from(config.channels),
                tag(config.codec_tag),
                config.codec_tag.as_ptr(),
                config.codec_tag.len() as c_int,
                &mut handle,
                message.as_mut_ptr(),
                ERROR_CAPACITY as c_int,
            )
        };
        if ret < 0 {
            return Err(open_error(ret, "audio"));
        }
        let handle = NonNull::new(handle).ok_or(Error::Codec(ret))?;
        let channels = usize::from(config.channels).max(1);
        Ok(Self {
            handle,
            channels,
            scratch: vec![0.0; AUDIO_SCRATCH_SAMPLES * channels],
        })
    }

    pub fn channels(&self) -> usize {
        self.channels
    }

    pub fn send(&mut self, data: &[u8]) -> Result<(), Error> {
        let size = c_int::try_from(data.len()).map_err(|_| Error::Malformed("packet size"))?;
        // SAFETY: the handle is live and the slice outlives the call.
        let ret = unsafe { sys::lforge_bink_audio_send(self.handle.as_ptr(), data.as_ptr(), size) };
        if ret < 0 {
            Err(Error::Codec(ret))
        } else {
            Ok(())
        }
    }

    /// Copies the next decoded frame into `out`, or reports that more input is
    /// needed.
    pub fn receive(&mut self, out: &mut AudioFrame) -> Result<bool, Error> {
        // SAFETY: the handle is live and the scratch buffer is large enough for
        // one frame at the configured channel count.
        let ret = unsafe {
            sys::lforge_bink_audio_receive(
                self.handle.as_ptr(),
                self.scratch.as_mut_ptr(),
                self.scratch.len() as c_int,
            )
        };
        if ret < 0 {
            return Err(Error::Codec(ret));
        }
        if ret == 0 {
            return Ok(false);
        }
        let samples = ret as usize;
        let total = samples * self.channels;
        out.samples = samples;
        out.channels = self.channels;
        out.data.clear();
        out.data
            .extend_from_slice(&self.scratch[..total.min(self.scratch.len())]);
        Ok(true)
    }
}

impl Drop for AudioDecoder {
    fn drop(&mut self) {
        // SAFETY: the handle was created by the library and is closed once.
        unsafe { sys::lforge_bink_audio_close(self.handle.as_ptr()) };
    }
}
