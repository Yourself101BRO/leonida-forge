//! Packet access to a KB2 payload.
//!
//! [`Container`] validates the frame index and exposes one frame at a time: the
//! video packet, the per-track audio records that precede it, and the header
//! fields a decoder needs to initialise. Nothing is decoded and no bytes are
//! copied; every accessor borrows the payload it was parsed from.

use std::io::{Read, Seek, SeekFrom};
use std::ops::Range;

use super::{
    AUDIO_ARRAY_LEN, Error, HEADER_LEN, INDEX_LEN, Limits, MAGIC_J, MAGIC_N, Variant, invalid,
    le_u32,
};

#[cfg(test)]
mod tests;

/// Audio descriptor of one track.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AudioTrack {
    /// The identifier stored in the third descriptor array.
    pub id: u32,
    /// Sample rate in Hz.
    pub rate: u16,
    /// Whether the track uses the discrete cosine transform variant.
    pub dct: bool,
    /// Channel count derived from the descriptor flags.
    pub channels: u16,
    /// The largest decoded record the header declares for this track.
    pub max_decoded: u32,
}

/// Fields a decoder needs before the first packet.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Header {
    pub variant: Variant,
    /// The signature word as stored, which selects the stream revision.
    pub codec_tag: [u8; 4],
    pub width: u32,
    pub height: u32,
    pub rate_num: u32,
    pub rate_den: u32,
    pub frame_count: u32,
    /// The header word at `+0x24`, which the video decoder takes as extradata.
    pub extradata: [u8; 4],
    /// The flags word at `+0x24` as a number, kept for display.
    pub flags: u32,
}

impl Header {
    /// Frame rate as a floating point ratio, or `None` when the header has none.
    pub fn rate(&self) -> Option<f64> {
        if self.rate_num == 0 || self.rate_den == 0 {
            return None;
        }
        Some(f64::from(self.rate_num) / f64::from(self.rate_den))
    }
}

/// One frame's packets.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FrameParts<'a> {
    pub index: u32,
    /// Whether the frame decodes without the previous one.
    pub independent: bool,
    /// The video packet bytes.
    pub video: &'a [u8],
    /// One record per audio track, empty when the track had no data. The first
    /// four bytes of a record hold its decoded size, and the decoder is given
    /// the record unchanged.
    pub audio: Vec<&'a [u8]>,
}

/// Random access to the bytes of one payload.
///
/// The payload is not held in memory: the index is read once, and a frame's
/// bytes are read when that frame is decoded. A byte slice and a file-backed
/// [`lforge_binary::Source`] both implement this.
pub trait PayloadSource {
    /// Payload length in bytes.
    fn len(&self) -> u64;

    fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Reads exactly `buf.len()` bytes at `offset`. A range outside the
    /// payload is an error, never a short read.
    fn read_exact_at(&mut self, offset: u64, buf: &mut [u8]) -> Result<(), Error>;
}

impl PayloadSource for &[u8] {
    fn len(&self) -> u64 {
        <[u8]>::len(self) as u64
    }

    fn read_exact_at(&mut self, offset: u64, buf: &mut [u8]) -> Result<(), Error> {
        let start = usize::try_from(offset).map_err(|_| invalid("the payload offset overflows"))?;
        let end = start
            .checked_add(buf.len())
            .ok_or_else(|| invalid("the payload offset overflows"))?;
        let bytes = self
            .get(start..end)
            .ok_or_else(|| invalid("the payload is truncated"))?;
        buf.copy_from_slice(bytes);
        Ok(())
    }
}

fn read_error(err: std::io::Error) -> Error {
    invalid(format!("the payload could not be read: {err}"))
}

impl PayloadSource for lforge_binary::Source {
    fn len(&self) -> u64 {
        lforge_binary::Source::len(self)
    }

    fn read_exact_at(&mut self, offset: u64, buf: &mut [u8]) -> Result<(), Error> {
        let end = offset
            .checked_add(buf.len() as u64)
            .ok_or_else(|| invalid("the payload offset overflows"))?;
        if end > lforge_binary::Source::len(self) {
            return Err(invalid("the payload is truncated"));
        }
        self.seek(SeekFrom::Start(offset)).map_err(read_error)?;
        self.read_exact(buf).map_err(read_error)
    }
}

/// The validated header, audio descriptors and frame index of one payload.
///
/// Reading the index is the only pass over the whole payload's bookkeeping; the
/// frame data itself is never touched here.
#[derive(Debug, Clone)]
pub struct Index {
    header: Header,
    tracks: Vec<AudioTrack>,
    /// Raw index entries, low bit included.
    entries: Vec<u32>,
    len: u64,
}

/// One frame's byte range inside the payload.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FrameExtent {
    pub index: u32,
    pub independent: bool,
    /// Payload offset of the frame's first audio record.
    pub start: u64,
    /// Frame bytes, audio records and the video packet together.
    pub len: u64,
}

/// Byte ranges of one frame's packets, relative to the frame's own bytes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FrameLayout {
    pub index: u32,
    pub independent: bool,
    pub video: Range<usize>,
    pub audio: Vec<Range<usize>>,
}

impl Index {
    /// Parses and validates the header, the audio descriptors and the frame
    /// index. Every stored offset is checked against the payload length.
    pub fn parse(source: &mut impl PayloadSource, limits: &Limits) -> Result<Self, Error> {
        let len = source.len();
        if len < HEADER_LEN as u64 {
            return Err(invalid("the header is truncated"));
        }
        if len > limits.max_len {
            return Err(invalid(format!(
                "the payload is {len} bytes, more than the {} byte limit",
                limits.max_len
            )));
        }
        if len > u64::from(u32::MAX) {
            return Err(invalid(format!(
                "the payload is {len} bytes, larger than a 32-bit frame offset can address"
            )));
        }
        let mut head = [0u8; HEADER_LEN];
        source.read_exact_at(0, &mut head)?;
        let variant = match &head[..4] {
            magic if magic == MAGIC_J => Variant::J,
            magic if magic == MAGIC_N => Variant::N,
            _ => return Err(Error::NotKB2),
        };
        let at =
            |offset: usize| le_u32(&head, offset).ok_or_else(|| invalid("the header is truncated"));
        let frame_count = at(0x08)?;
        let width = at(0x14)?;
        let height = at(0x18)?;
        let rate_num = at(0x1C)?;
        let rate_den = at(0x20)?;
        let flags = at(0x24)?;
        let tracks = at(0x28)?;
        if frame_count == 0 {
            return Err(invalid("the header declares no frames"));
        }
        if frame_count > limits.max_frames {
            return Err(invalid(format!(
                "the header declares {frame_count} frames, more than the {} limit",
                limits.max_frames
            )));
        }
        if tracks > limits.max_tracks {
            return Err(invalid(format!(
                "the header declares {tracks} tracks, more than the {} limit",
                limits.max_tracks
            )));
        }
        if width == 0 || height == 0 {
            return Err(invalid("the header declares an empty frame"));
        }

        let descriptors = HEADER_LEN + AUDIO_ARRAY_LEN * tracks as usize;
        if descriptors as u64 > len {
            return Err(invalid("the audio descriptors are truncated"));
        }
        let mut block = vec![0u8; AUDIO_ARRAY_LEN * tracks as usize];
        source.read_exact_at(HEADER_LEN as u64, &mut block)?;
        let mut audio = Vec::with_capacity(tracks as usize);
        for index in 0..tracks as usize {
            let max_decoded = le_u32(&block, 4 * index).unwrap_or(0);
            let rate_flags = le_u32(&block, 4 * tracks as usize + 4 * index).unwrap_or(0);
            let id = le_u32(&block, 8 * tracks as usize + 4 * index).unwrap_or(0);
            let rate = (rate_flags & 0xFFFF) as u16;
            let track_flags = (rate_flags >> 16) as u16;
            if rate == 0 {
                return Err(invalid("an audio track declares a zero sample rate"));
            }
            audio.push(AudioTrack {
                id,
                rate,
                dct: track_flags & AUD_USEDCT != 0,
                channels: if track_flags & AUD_STEREO != 0 { 2 } else { 1 },
                max_decoded,
            });
        }

        let entries_len = frame_count as usize + 1;
        let table_len = entries_len
            .checked_mul(INDEX_LEN)
            .ok_or_else(|| invalid("the frame index length overflows"))?;
        let table_end = descriptors
            .checked_add(table_len)
            .ok_or_else(|| invalid("the frame index length overflows"))?;
        if table_end as u64 > len {
            return Err(invalid("the frame index is truncated"));
        }
        let mut table = vec![0u8; table_len];
        source.read_exact_at(descriptors as u64, &mut table)?;
        let mut entries = Vec::with_capacity(entries_len);
        let mut previous = 0u32;
        for index in 0..entries_len {
            let raw = le_u32(&table, index * INDEX_LEN)
                .ok_or_else(|| invalid("the frame index is truncated"))?;
            let offset = raw & !1;
            if index > 0 && offset < previous {
                return Err(invalid(format!(
                    "frame entry {index} holds {offset:#x}, below the previous entry {previous:#x}"
                )));
            }
            previous = offset;
            entries.push(raw);
        }
        if entries[0] & !1 != table_end as u32 {
            return Err(invalid(
                "the first frame does not start at the end of the frame index",
            ));
        }
        let extent = entries[entries_len - 1] & !1;
        if u64::from(extent) != len {
            return Err(invalid(format!(
                "the last frame entry holds {extent:#x}, not the payload length {len:#x}"
            )));
        }

        let mut codec_tag = [0u8; 4];
        codec_tag.copy_from_slice(&head[..4]);
        let mut extradata = [0u8; 4];
        extradata.copy_from_slice(&head[0x24..0x28]);

        Ok(Self {
            header: Header {
                variant,
                codec_tag,
                width,
                height,
                rate_num,
                rate_den,
                frame_count,
                extradata,
                flags,
            },
            tracks: audio,
            entries,
            len,
        })
    }

    pub fn header(&self) -> &Header {
        &self.header
    }

    pub fn audio_tracks(&self) -> &[AudioTrack] {
        &self.tracks
    }

    pub fn frame_count(&self) -> u32 {
        self.header.frame_count
    }

    /// Payload length the index was validated against.
    pub fn len(&self) -> u64 {
        self.len
    }

    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    /// Whether the frame decodes without the previous one. The first frame
    /// always does; later frames carry the marker in the low bit of their own
    /// index entry.
    pub fn is_independent(&self, index: u32) -> bool {
        match self.entries.get(index as usize) {
            Some(raw) => index == 0 || raw & 1 != 0,
            None => false,
        }
    }

    /// The first independently decodable frame at or after `from`.
    ///
    /// A decoder that has fallen behind can restart at such a frame without
    /// decoding the ones it skipped, because no frame after it depends on
    /// them. `None` means the rest of the movie is one dependent run, so there
    /// is nowhere to restart before the end.
    pub fn next_independent_at_or_after(&self, from: u32) -> Option<u32> {
        if from >= self.header.frame_count {
            return None;
        }
        if from == 0 {
            return Some(0);
        }
        let start = from as usize;
        let end = self.header.frame_count as usize;
        self.entries.get(start..end).and_then(|entries| {
            entries
                .iter()
                .position(|raw| raw & 1 != 0)
                .map(|offset| start as u32 + offset as u32)
        })
    }

    /// Byte range of one frame, from its audio records to the next frame.
    pub fn extent(&self, index: u32) -> Result<FrameExtent, Error> {
        if index >= self.header.frame_count {
            return Err(invalid(format!(
                "frame {index} is past the {} frame count",
                self.header.frame_count
            )));
        }
        let start = self
            .entries
            .get(index as usize)
            .map(|raw| u64::from(raw & !1))
            .ok_or_else(|| invalid(format!("frame {index} has no byte range")))?;
        let end = self
            .entries
            .get(index as usize + 1)
            .map(|raw| u64::from(raw & !1))
            .ok_or_else(|| invalid(format!("frame {index} has no byte range")))?;
        if start >= end || end > self.len {
            return Err(invalid(format!("frame {index} has no byte range")));
        }
        Ok(FrameExtent {
            index,
            independent: self.is_independent(index),
            start,
            len: end - start,
        })
    }

    /// Splits one frame's bytes into its audio records and its video packet.
    ///
    /// `bytes` is the frame's own range: `extent.len` bytes starting at
    /// `extent.start`. Record sizes are checked against the frame end, so a
    /// truncated record is an error rather than a short packet.
    pub fn frame_layout(&self, extent: FrameExtent, bytes: &[u8]) -> Result<FrameLayout, Error> {
        if bytes.len() as u64 != extent.len {
            return Err(invalid("the frame bytes do not match the frame extent"));
        }
        let end = bytes.len();
        let mut at = 0usize;
        let mut audio = Vec::with_capacity(self.tracks.len());
        for track in 0..self.tracks.len() {
            let Some(header) = bytes.get(at..at + 4) else {
                return Err(invalid(format!(
                    "frame {} track {track} has no record inside the frame",
                    extent.index
                )));
            };
            let size = u32::from_le_bytes(header.try_into().expect("four bytes")) as usize;
            if size == 0 {
                at += 4;
                audio.push(at..at);
                continue;
            }
            let data = at + 4;
            let next = data
                .checked_add(size)
                .filter(|next| *next <= end)
                .ok_or_else(|| {
                    invalid(format!(
                        "frame {} track {track} record ends past the frame",
                        extent.index
                    ))
                })?;
            audio.push(data..next);
            at = next;
        }
        Ok(FrameLayout {
            index: extent.index,
            independent: extent.independent,
            video: at..end,
            audio,
        })
    }
}

/// A validated view over one whole KB2 payload held in memory.
#[derive(Debug, Clone)]
pub struct Container<'a> {
    bytes: &'a [u8],
    index: Index,
}

const AUD_USEDCT: u16 = 0x1000;
const AUD_STEREO: u16 = 0x2000;

impl<'a> Container<'a> {
    /// Parses and validates the header, the audio descriptors and the frame
    /// index. Every stored offset is checked against the payload.
    pub fn parse(bytes: &'a [u8], limits: &Limits) -> Result<Self, Error> {
        let index = Index::parse(&mut &*bytes, limits)?;
        Ok(Self { bytes, index })
    }

    pub fn header(&self) -> &Header {
        self.index.header()
    }

    /// The validated index this view was parsed with.
    pub fn index(&self) -> &Index {
        &self.index
    }

    pub fn audio_tracks(&self) -> &[AudioTrack] {
        self.index.audio_tracks()
    }

    pub fn frame_count(&self) -> u32 {
        self.index.frame_count()
    }

    /// Whether the frame decodes without the previous one. The first frame
    /// always does; later frames carry the marker in the low bit of their own
    /// index entry.
    pub fn is_independent(&self, index: u32) -> bool {
        self.index.is_independent(index)
    }

    /// The video packet and audio records of one frame.
    pub fn frame(&self, index: u32) -> Result<FrameParts<'a>, Error> {
        let extent = self.index.extent(index)?;
        let start =
            usize::try_from(extent.start).map_err(|_| invalid("the payload offset overflows"))?;
        let end = usize::try_from(extent.start + extent.len)
            .map_err(|_| invalid("the payload offset overflows"))?;
        let bytes = &self.bytes[start..end];
        let layout = self.index.frame_layout(extent, bytes)?;
        Ok(FrameParts {
            index: layout.index,
            independent: layout.independent,
            video: &bytes[layout.video],
            audio: layout
                .audio
                .iter()
                .map(|range| &bytes[range.clone()])
                .collect(),
        })
    }
}
