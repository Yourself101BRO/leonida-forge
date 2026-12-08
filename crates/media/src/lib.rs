//! Audio media decoded from archive entries, without a UI or an audio device.
//!
//! The container is read by `lforge-rage9`; this crate names the codec, derives
//! the stream's duration from the packet framing and decodes packets through a
//! separately maintained codec library. Nothing here touches GPUI, a window or
//! an output device, so the same logic serves a future native window.

use std::fmt;
use std::time::Duration;

use lforge_rage9::adat;

pub mod bink;
mod opus;
pub mod pipeline;
pub mod pixel;
mod resample;
pub mod wav;

pub use opus::Decoder;
pub use resample::Resampler;

/// The codec a stream's packets are encoded with.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Codec {
    /// Codec byte `0x0B`: Opus, verified by decoding native streams and
    /// comparing two independent decoders.
    Opus,
    /// A codec byte this build does not decode.
    Unsupported(u8),
}

impl Codec {
    pub fn name(&self) -> &'static str {
        match self {
            Codec::Opus => "Opus",
            Codec::Unsupported(_) => "unsupported",
        }
    }
}

/// One playable stream of a container.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Stream {
    /// Position in the container's record order.
    pub index: usize,
    pub codec: Codec,
    /// Sample rate in Hz as the descriptor declares it.
    pub sample_rate: u32,
    /// Channel count, from the packet framing.
    pub channels: u16,
    /// Frames the packets decode to, at `sample_rate`.
    pub frames: u64,
    /// Packets the framing yields.
    pub packets: usize,
    /// The descriptor's declared value. Its unit is not established, so it is
    /// reported rather than used as a duration.
    pub declared: u32,
}

impl Stream {
    pub fn duration(&self) -> Duration {
        if self.sample_rate == 0 {
            return Duration::ZERO;
        }
        Duration::from_secs_f64(self.frames as f64 / f64::from(self.sample_rate))
    }

    pub fn playable(&self) -> bool {
        matches!(self.codec, Codec::Opus) && self.frames > 0 && self.channels > 0
    }
}

/// Every stream of one ADAT container, in record order.
#[derive(Debug)]
pub struct Bank {
    streams: Vec<Stream>,
    payload: usize,
}

impl Bank {
    /// Pairs the container's stream records with their descriptors and derives
    /// each stream's channel count and duration from its packet framing.
    pub fn open(bytes: &[u8]) -> Result<Self, Error> {
        let streams = adat::streams(bytes).map_err(|err| Error::Container(err.to_string()))?;
        let mut out = Vec::with_capacity(streams.len());
        for stream in &streams {
            let codec = match stream.codec {
                adat::CODEC_FRAMED => Codec::Opus,
                other => Codec::Unsupported(other),
            };
            let packets = adat::packets(stream);
            let mut frames = 0u64;
            let mut channels = 0u16;
            let mut consistent = true;
            if codec == Codec::Opus {
                for packet in &packets {
                    let toc = opus::toc(packet).ok_or_else(|| {
                        Error::Packets(format!(
                            "stream {} carries a packet shorter than an Opus frame header",
                            stream.index
                        ))
                    })?;
                    if channels == 0 {
                        channels = toc.channels;
                    } else if channels != toc.channels {
                        consistent = false;
                    }
                    frames += toc.samples(u64::from(stream.rate.max(1)));
                }
            }
            if !consistent {
                return Err(Error::Packets(format!(
                    "stream {} changes its channel count between packets",
                    stream.index
                )));
            }
            out.push(Stream {
                index: stream.index,
                codec,
                sample_rate: u32::from(stream.rate),
                channels,
                frames,
                packets: packets.len(),
                declared: stream.declared,
            });
        }
        Ok(Self {
            streams: out,
            payload: bytes.len(),
        })
    }

    pub fn streams(&self) -> &[Stream] {
        &self.streams
    }

    pub fn stream(&self, index: usize) -> Option<&Stream> {
        self.streams.get(index)
    }

    /// Bytes of the payload the bank was read from.
    pub fn payload_len(&self) -> usize {
        self.payload
    }

    pub fn playable(&self) -> impl Iterator<Item = &Stream> {
        self.streams.iter().filter(|stream| stream.playable())
    }
}

/// Why a container or one of its streams cannot be used.
#[derive(Debug)]
pub enum Error {
    Container(String),
    Packets(String),
    NoSuchStream(usize),
    Unsupported(Codec),
    Decode(String),
    /// The stream cannot be written as a WAV file.
    Wav(String),
    /// The caller cancelled the work.
    Cancelled,
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Error::Container(reason) => write!(f, "the container cannot be read: {reason}"),
            Error::Packets(reason) => write!(f, "the packet framing cannot be read: {reason}"),
            Error::NoSuchStream(index) => write!(f, "the container has no stream {index}"),
            Error::Unsupported(codec) => {
                write!(f, "codec {} is not supported", codec.name())
            }
            Error::Decode(reason) => write!(f, "the stream cannot be decoded: {reason}"),
            Error::Wav(reason) => write!(f, "the stream cannot be written as WAV: {reason}"),
            Error::Cancelled => f.write_str("the export was cancelled"),
        }
    }
}

impl std::error::Error for Error {}

#[cfg(test)]
pub(crate) mod fixtures {
    //! Synthetic containers for the crate's own tests. No game data is used.

    use lforge_rage9::adat;

    /// A CELT fullband stereo packet of 20 ms silence (RFC 6716 figure 2).
    pub const SILENT_STEREO: [u8; 3] = [0xFC, 0xFF, 0xFE];

    /// The same packet in mono.
    pub const SILENT_MONO: [u8; 3] = [0xF8, 0xFF, 0xFE];

    /// Builds a one-stream ADAT container of variant `0xFF21`.
    pub fn container(codec: u8, packets: &[&[u8]]) -> Vec<u8> {
        let streams = 1usize;
        let record_start = 0x14 + 10 * streams;
        let phrase_at = record_start + 2 * adat::RECORD_LEN as usize;
        let stream_at = phrase_at + 32;
        let mut body = Vec::new();
        for packet in packets {
            body.extend_from_slice(&(packet.len() as u16).to_le_bytes());
            body.extend_from_slice(packet);
        }
        body.resize(adat::BLOCK_LEN, 0);
        let data_offset = phrase_at;
        let mut bytes = vec![0u8; record_start];
        bytes[..4].copy_from_slice(b"ADAT");
        bytes[4..6].copy_from_slice(&1u16.to_le_bytes());
        bytes[6..8].copy_from_slice(&0xFF21u16.to_le_bytes());
        bytes[8..12].copy_from_slice(&(streams as u32).to_le_bytes());
        bytes[12..16].copy_from_slice(&(data_offset as u32).to_le_bytes());
        let phrase = (u64::from(adat::TYPE_PHRASE) << 56) | ((32u64) << 28) | phrase_at as u64;
        let stream =
            (u64::from(adat::TYPE_STREAM) << 56) | ((body.len() as u64) << 28) | stream_at as u64;
        bytes.extend_from_slice(&phrase.to_le_bytes());
        bytes.extend_from_slice(&stream.to_le_bytes());
        let mut phrase_body = vec![0u8; 32];
        phrase_body[..4].copy_from_slice(&(packets.len() as u32 * 1920).to_le_bytes());
        phrase_body[8..10].copy_from_slice(&48_000u16.to_le_bytes());
        phrase_body[0x1C] = codec;
        bytes.extend_from_slice(&phrase_body);
        bytes.extend_from_slice(&body);
        bytes
    }

    /// Builds a container of `count` copies of `silence`.
    pub fn silence_bank(silence: &[u8], count: usize) -> Vec<u8> {
        let packets: Vec<&[u8]> = std::iter::repeat_n(silence, count).collect();
        container(adat::CODEC_FRAMED, &packets)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    use super::fixtures::{SILENT_STEREO, container};

    #[test]
    fn a_stream_reports_what_the_packets_establish() {
        let bytes = container(adat::CODEC_FRAMED, &[&SILENT_STEREO, &SILENT_STEREO]);
        let bank = Bank::open(&bytes).unwrap();
        let stream = &bank.streams()[0];
        assert_eq!(stream.codec, Codec::Opus);
        assert_eq!(stream.sample_rate, 48_000);
        assert_eq!(stream.channels, 2);
        assert_eq!(stream.packets, 2);
        assert_eq!(stream.frames, 1_920);
        assert_eq!(stream.duration(), Duration::from_millis(40));
        assert!(stream.playable());
    }

    #[test]
    fn an_unclassified_codec_stays_unsupported() {
        let bytes = container(adat::CODEC_SIZE_ONLY, &[&[0, 0, 0, 0]]);
        let bank = Bank::open(&bytes).unwrap();
        let stream = &bank.streams()[0];
        assert_eq!(stream.codec, Codec::Unsupported(adat::CODEC_SIZE_ONLY));
        assert!(!stream.playable());
        assert!(matches!(
            Decoder::new(&Arc::new(bytes), stream),
            Err(Error::Unsupported(_))
        ));
    }

    #[test]
    fn decoding_yields_the_frames_the_packets_declare() {
        let bytes = container(adat::CODEC_FRAMED, &[&SILENT_STEREO, &SILENT_STEREO]);
        let bank = Bank::open(&bytes).unwrap();
        let stream = &bank.streams()[0];
        let mut decoder = Decoder::new(&Arc::new(bytes), stream).unwrap();
        let mut out = Vec::new();
        assert_eq!(decoder.decode_next(&mut out).unwrap(), 960);
        assert_eq!(out.len(), 960 * 2);
        assert_eq!(decoder.decode_next(&mut out).unwrap(), 960);
        assert_eq!(decoder.decode_next(&mut out).unwrap(), 0);
        assert!(out.is_empty());
    }

    #[test]
    fn seeking_drops_the_frames_before_the_target() {
        let bytes = container(adat::CODEC_FRAMED, &[&SILENT_STEREO, &SILENT_STEREO]);
        let bank = Bank::open(&bytes).unwrap();
        let stream = &bank.streams()[0];
        let mut decoder = Decoder::new(&Arc::new(bytes), stream).unwrap();
        let mut out = Vec::new();
        decoder.seek(1_000);
        assert_eq!(decoder.decode_next(&mut out).unwrap(), 920);
        assert_eq!(out.len(), 920 * 2);
        assert_eq!(decoder.decode_next(&mut out).unwrap(), 0);
    }

    #[test]
    fn a_packet_shorter_than_its_header_is_refused() {
        // Code 3 reads the frame count from a second byte that is missing.
        let bytes = container(adat::CODEC_FRAMED, &[&[0xFF]]);
        let result = Bank::open(&bytes);
        assert!(matches!(result, Err(Error::Packets(_))), "{result:?}");
    }

    #[test]
    fn a_stream_that_changes_its_channel_count_is_refused() {
        let mono = super::fixtures::SILENT_MONO;
        let bytes = container(adat::CODEC_FRAMED, &[&SILENT_STEREO, &mono]);
        let result = Bank::open(&bytes);
        assert!(matches!(result, Err(Error::Packets(_))), "{result:?}");
    }
}
