//! Packet access to a KB2 payload.
//!
//! [`Container`] validates the frame index and exposes one frame at a time: the
//! video packet, the per-track audio records that precede it, and the header
//! fields a decoder needs to initialise. Nothing is decoded and no bytes are
//! copied; every accessor borrows the payload it was parsed from.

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

/// A validated view over one KB2 payload.
#[derive(Debug, Clone)]
pub struct Container<'a> {
    bytes: &'a [u8],
    header: Header,
    tracks: Vec<AudioTrack>,
    /// Raw index entries, low bit included.
    entries: Vec<u32>,
}

const AUD_USEDCT: u16 = 0x1000;
const AUD_STEREO: u16 = 0x2000;

impl<'a> Container<'a> {
    /// Parses and validates the header, the audio descriptors and the frame
    /// index. Every stored offset is checked against the payload.
    pub fn parse(bytes: &'a [u8], limits: &Limits) -> Result<Self, Error> {
        let variant = match bytes.get(..4) {
            Some(magic) if magic == MAGIC_J => Variant::J,
            Some(magic) if magic == MAGIC_N => Variant::N,
            _ => return Err(Error::NotKB2),
        };
        if bytes.len() < HEADER_LEN {
            return Err(invalid("the header is truncated"));
        }
        if bytes.len() as u64 > limits.max_len {
            return Err(invalid(format!(
                "the payload is {} bytes, more than the {} byte limit",
                bytes.len(),
                limits.max_len
            )));
        }
        let at =
            |offset: usize| le_u32(bytes, offset).ok_or_else(|| invalid("the header is truncated"));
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
        if descriptors > bytes.len() {
            return Err(invalid("the audio descriptors are truncated"));
        }
        let mut audio = Vec::with_capacity(tracks as usize);
        for index in 0..tracks as usize {
            let max_decoded = at(HEADER_LEN + 4 * index)?;
            let rate_flags = at(HEADER_LEN + 4 * tracks as usize + 4 * index)?;
            let id = at(HEADER_LEN + 8 * tracks as usize + 4 * index)?;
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
        let table_end = descriptors
            .checked_add(entries_len * INDEX_LEN)
            .ok_or_else(|| invalid("the frame index length overflows"))?;
        if table_end > bytes.len() {
            return Err(invalid("the frame index is truncated"));
        }
        let mut entries = Vec::with_capacity(entries_len);
        let mut previous = 0u32;
        for index in 0..entries_len {
            let raw = at(descriptors + index * INDEX_LEN)?;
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
        if extent as usize != bytes.len() {
            return Err(invalid(format!(
                "the last frame entry holds {extent:#x}, not the payload length {:#x}",
                bytes.len()
            )));
        }

        let mut codec_tag = [0u8; 4];
        codec_tag.copy_from_slice(&bytes[..4]);
        let mut extradata = [0u8; 4];
        extradata.copy_from_slice(&bytes[0x24..0x28]);

        Ok(Self {
            bytes,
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

    /// Whether the frame decodes without the previous one. The first frame
    /// always does; later frames carry the marker in the low bit of their own
    /// index entry.
    pub fn is_independent(&self, index: u32) -> bool {
        match self.entries.get(index as usize) {
            Some(raw) => index == 0 || raw & 1 != 0,
            None => false,
        }
    }

    /// Byte range of one frame, from its audio records to the next frame.
    fn frame_range(&self, index: u32) -> Option<(usize, usize)> {
        let start = (*self.entries.get(index as usize)? & !1) as usize;
        let end = (*self.entries.get(index as usize + 1)? & !1) as usize;
        if start >= end || end > self.bytes.len() {
            return None;
        }
        Some((start, end))
    }

    /// The video packet and audio records of one frame.
    pub fn frame(&self, index: u32) -> Result<FrameParts<'a>, Error> {
        if index >= self.header.frame_count {
            return Err(invalid(format!(
                "frame {index} is past the {} frame count",
                self.header.frame_count
            )));
        }
        let (start, end) = self
            .frame_range(index)
            .ok_or_else(|| invalid(format!("frame {index} has no byte range")))?;
        let mut at = start;
        let mut audio = Vec::with_capacity(self.tracks.len());
        for track in 0..self.tracks.len() {
            if at + 4 > end {
                return Err(invalid(format!(
                    "frame {index} track {track} has no record inside the frame"
                )));
            }
            let size = le_u32(self.bytes, at).unwrap_or(0) as usize;
            if size == 0 {
                at += 4;
                audio.push(&self.bytes[at..at]);
                continue;
            }
            let data = at + 4;
            let next = data
                .checked_add(size)
                .filter(|next| *next <= end)
                .ok_or_else(|| {
                    invalid(format!(
                        "frame {index} track {track} record ends past the frame"
                    ))
                })?;
            audio.push(&self.bytes[data..next]);
            at = next;
        }
        Ok(FrameParts {
            index,
            independent: self.is_independent(index),
            video: &self.bytes[at..end],
            audio,
        })
    }
}
