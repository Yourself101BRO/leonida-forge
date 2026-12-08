//! Bink video playback: container packets, decoder state and seeking.
//!
//! The session owns the decoder and the container view, and is driven one frame
//! at a time by the caller. It holds no window, no device and no thread, so the
//! desktop can run it on a worker and tests can step it directly.

use std::fmt;

use lforge_bink2::{AudioConfig, AudioDecoder, AudioFrame, VideoConfig, VideoDecoder, VideoFrame};
use lforge_rage9::kb2::{self, AudioTrack, Container, Index, Limits, PayloadSource};

/// Where a seek starts decoding, in order to reach `target`.
///
/// A frame that does not depend on the previous one can be decoded on its own,
/// so the search walks back to the closest such frame and never past the first.
pub fn seek_start(container: &Container<'_>, target: u32) -> u32 {
    seek_start_at(container.index(), target)
}

fn seek_start_at(index: &Index, target: u32) -> u32 {
    let target = target.min(index.frame_count().saturating_sub(1));
    let mut frame = target;
    while frame > 0 && !index.is_independent(frame) {
        frame -= 1;
    }
    frame
}

#[derive(Debug)]
pub enum Error {
    /// The payload is not a playable container.
    Container(lforge_rage9::kb2::Error),
    /// The decoder rejected the stream or a packet.
    Decode(lforge_bink2::Error),
    /// No frame has this index.
    NoSuchFrame(u32),
    /// The decoder produced nothing for a packet it accepted.
    NoFrame(u32),
    /// The audio track has no decoder.
    NoSuchTrack(usize),
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Error::Container(reason) => write!(f, "{reason}"),
            Error::Decode(reason) => write!(f, "{reason}"),
            Error::NoSuchFrame(index) => write!(f, "the video has no frame {index}"),
            Error::NoFrame(index) => write!(f, "frame {index} decoded to nothing"),
            Error::NoSuchTrack(index) => write!(f, "the video has no audio track {index}"),
        }
    }
}

impl std::error::Error for Error {}

impl From<lforge_rage9::kb2::Error> for Error {
    fn from(reason: lforge_rage9::kb2::Error) -> Self {
        Error::Container(reason)
    }
}

impl From<lforge_bink2::Error> for Error {
    fn from(reason: lforge_bink2::Error) -> Self {
        Error::Decode(reason)
    }
}

/// Geometry and timing of one movie.
#[derive(Debug, Clone, PartialEq)]
pub struct Info {
    pub width: u32,
    pub height: u32,
    pub frame_count: u32,
    /// Frames per second, absent when the header declares no rate.
    pub rate: Option<f64>,
    pub tracks: Vec<AudioTrack>,
}

impl Info {
    /// Presentation time of one frame index.
    pub fn time_of(&self, index: u32) -> std::time::Duration {
        match self.rate {
            Some(rate) if rate > 0.0 => std::time::Duration::from_secs_f64(f64::from(index) / rate),
            _ => std::time::Duration::ZERO,
        }
    }

    /// Total duration, from the frame count and the rate.
    pub fn duration(&self) -> std::time::Duration {
        self.time_of(self.frame_count)
    }

    /// The frame whose presentation time is at or after `time`.
    ///
    /// Audio records follow video frames, so this is the record a resynchronized
    /// audio path must continue from: the one belonging to the instant the media
    /// clock has reached, never one later than that.
    pub fn frame_at(&self, time: std::time::Duration) -> u32 {
        if self.frame_count == 0 {
            return 0;
        }
        match self.rate {
            Some(rate) if rate > 0.0 => {
                let seconds = time.as_secs_f64().max(0.0);
                let index = (seconds * rate).ceil();
                #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
                let index = index as u32;
                index.min(self.frame_count.saturating_sub(1))
            }
            _ => 0,
        }
    }
}

/// Where a movie's payload bytes are read from.
///
/// The container addresses arbitrary offsets while decoding and seeking, so the
/// payload is a seekable source rather than a slice. A file keeps memory bounded
/// by the index and one frame; memory is for callers that already hold the
/// bytes.
pub enum Payload {
    /// Bytes already in memory.
    Memory(Vec<u8>),
    /// An owned, seekable file.
    File(lforge_binary::Source),
}

impl Payload {
    /// Copies a slice into an owned payload.
    pub fn from_slice(bytes: &[u8]) -> Self {
        Self::Memory(bytes.to_vec())
    }

    /// Takes over a file opened for reading and keeps it open for the movie's
    /// lifetime.
    pub fn from_file(file: std::fs::File) -> std::io::Result<Self> {
        Ok(Self::File(lforge_binary::Source::from_file(file)?))
    }

    /// Payload length in bytes.
    pub fn len(&self) -> u64 {
        match self {
            Self::Memory(bytes) => bytes.len() as u64,
            Self::File(source) => lforge_binary::Source::len(source),
        }
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

impl PayloadSource for Payload {
    fn len(&self) -> u64 {
        Payload::len(self)
    }

    fn read_exact_at(&mut self, offset: u64, buf: &mut [u8]) -> Result<(), kb2::Error> {
        match self {
            Self::Memory(bytes) => (&mut &bytes[..]).read_exact_at(offset, buf),
            Self::File(source) => source.read_exact_at(offset, buf),
        }
    }
}

/// A decoding session over one payload.
///
/// Only the payload's index is held; each packet is read into one bounded
/// buffer that is reused, so memory does not grow with the movie.
pub struct Movie {
    index: Index,
    payload: Payload,
    /// Bytes of the frame currently loaded, reused between frames.
    packet: Vec<u8>,
    /// Bytes of the frame an audio record is read from. Audio keeps its own
    /// buffer so its reads never depend on the video decoder's position.
    audio_packet: Vec<u8>,
    info: Info,
    video: VideoDecoder,
    audio: Vec<Option<AudioDecoder>>,
    /// Receives one audio frame at a time before it is appended to the caller's
    /// buffer.
    audio_scratch: AudioFrame,
    /// Index the decoder is positioned to produce next.
    next: u32,
    /// Threads the video decoder was opened with, reused when it is reset.
    threads: usize,
}

impl Movie {
    /// Opens the payload and the decoders named by its header.
    ///
    /// An audio track whose decoder cannot open is kept as `None` so the video
    /// still plays; [`Movie::audio_unavailable`] reports which ones.
    pub fn open(payload: Payload, limits: &Limits) -> Result<Self, Error> {
        Self::open_with_threads(payload, limits, 1)
    }

    /// Opens the movie with an explicit limit on decoder threads.
    ///
    /// The Bink decoder is asked for `threads` and uses what it supports; one
    /// keeps decoding on the calling thread.
    pub fn open_with_threads(
        mut payload: Payload,
        limits: &Limits,
        threads: usize,
    ) -> Result<Self, Error> {
        let index = Index::parse(&mut payload, limits)?;
        let header = *index.header();
        let video = VideoDecoder::open(&VideoConfig {
            width: header.width,
            height: header.height,
            codec_tag: header.codec_tag,
            extradata: header.extradata,
            threads,
        })?;
        let mut audio = Vec::with_capacity(index.audio_tracks().len());
        for track in index.audio_tracks() {
            let opened = AudioDecoder::open(&AudioConfig {
                dct: track.dct,
                sample_rate: u32::from(track.rate),
                channels: track.channels,
                codec_tag: header.codec_tag,
            })
            .ok();
            audio.push(opened);
        }
        let info = Info {
            width: header.width,
            height: header.height,
            frame_count: header.frame_count,
            rate: header.rate(),
            tracks: index.audio_tracks().to_vec(),
        };
        Ok(Self {
            index,
            payload,
            packet: Vec::new(),
            audio_packet: Vec::new(),
            info,
            video,
            audio,
            audio_scratch: AudioFrame::default(),
            next: 0,
            threads,
        })
    }

    pub fn info(&self) -> &Info {
        &self.info
    }

    /// The validated container header.
    pub fn header(&self) -> &kb2::Header {
        self.index.header()
    }

    /// Payload length in bytes.
    pub fn payload_len(&self) -> u64 {
        self.payload.len()
    }

    /// Capacity of the reused packet buffer, for memory diagnostics.
    pub fn packet_capacity(&self) -> usize {
        self.packet.capacity()
    }

    /// Audio indices whose decoder failed to open.
    pub fn audio_unavailable(&self) -> Vec<usize> {
        self.audio
            .iter()
            .enumerate()
            .filter_map(|(index, decoder)| decoder.is_none().then_some(index))
            .collect()
    }

    /// The frame the decoder will produce on the next call.
    pub fn position(&self) -> u32 {
        self.next
    }

    /// Reads the bytes of one frame into the packet buffer and splits them.
    fn load(&mut self, index: u32) -> Result<kb2::FrameLayout, Error> {
        Self::load_into(&self.index, &mut self.payload, &mut self.packet, index)
    }

    /// Reads one frame's bytes into the audio buffer and splits them.
    fn load_audio(&mut self, index: u32) -> Result<kb2::FrameLayout, Error> {
        Self::load_into(
            &self.index,
            &mut self.payload,
            &mut self.audio_packet,
            index,
        )
    }

    fn load_into(
        index: &Index,
        payload: &mut Payload,
        buffer: &mut Vec<u8>,
        frame: u32,
    ) -> Result<kb2::FrameLayout, Error> {
        let extent = index.extent(frame)?;
        let len = usize::try_from(extent.len).map_err(|_| {
            Error::Container(kb2::Error::Invalid(
                "the frame is larger than this platform can address".to_string(),
            ))
        })?;
        if len > buffer.len() {
            buffer
                .try_reserve_exact(len - buffer.len())
                .map_err(|err| {
                    Error::Container(kb2::Error::Invalid(format!(
                        "not enough memory for the {len} byte frame: {err}"
                    )))
                })?;
        }
        buffer.resize(len, 0);
        payload.read_exact_at(extent.start, buffer)?;
        Ok(index.frame_layout(extent, buffer)?)
    }

    /// Decodes frame `next` into `out`. The caller must advance in order; use
    /// [`Movie::seek`] to jump.
    pub fn decode_next(&mut self, out: &mut VideoFrame) -> Result<u32, Error> {
        let index = self.next;
        let layout = self.load(index)?;
        {
            let Self { packet, video, .. } = self;
            video.send(&packet[layout.video.clone()], layout.independent)?;
            if !video.receive(out)? {
                return Err(Error::NoFrame(index));
            }
        }
        self.next = index.saturating_add(1);
        Ok(index)
    }

    /// Positions the decoder so that `decode_next` produces `target` or the
    /// closest following frame it can reach.
    ///
    /// Frames between the preceding independently decodable frame and `target`
    /// are decoded and discarded, because they build the reference state the
    /// target needs.
    pub fn seek(&mut self, target: u32, scratch: &mut VideoFrame) -> Result<u32, Error> {
        if target >= self.info.frame_count {
            return Err(Error::NoSuchFrame(target));
        }
        if target == self.next {
            return Ok(target);
        }
        let start = seek_start_at(&self.index, target);
        self.reset_video()?;
        for index in start..target {
            let layout = self.load(index)?;
            let Self { packet, video, .. } = self;
            video.send(&packet[layout.video.clone()], layout.independent)?;
            let _ = video.receive(scratch)?;
        }
        self.next = target;
        Ok(target)
    }

    fn reset_video(&mut self) -> Result<(), Error> {
        let header = *self.index.header();
        self.video = VideoDecoder::open(&VideoConfig {
            width: header.width,
            height: header.height,
            codec_tag: header.codec_tag,
            extradata: header.extradata,
            threads: self.threads,
        })?;
        self.next = 0;
        Ok(())
    }

    /// Recreates the audio decoders, so a seek starts them from a clean state
    /// instead of continuing a stream that no longer follows the record order.
    pub fn reset_audio(&mut self) {
        let header = *self.index.header();
        let mut audio = Vec::with_capacity(self.index.audio_tracks().len());
        for track in self.index.audio_tracks() {
            let opened = AudioDecoder::open(&AudioConfig {
                dct: track.dct,
                sample_rate: u32::from(track.rate),
                channels: track.channels,
                codec_tag: header.codec_tag,
            })
            .ok();
            audio.push(opened);
        }
        self.audio = audio;
        self.audio_scratch = AudioFrame::default();
    }

    /// The first frame at or after `from` that decodes on its own.
    pub fn next_independent_at_or_after(&self, from: u32) -> Option<u32> {
        self.index.next_independent_at_or_after(from)
    }

    /// Whether one frame is marked independent in the index.
    pub fn is_independent(&self, index: u32) -> bool {
        self.index.is_independent(index)
    }

    /// Decodes every frame the record of `index` produces for `track`, appending
    /// the interleaved samples to `out`.
    ///
    /// Returns the number of samples per channel, or zero when the frame carries
    /// no record for that track, which is normal on the first frames of a track
    /// that starts late.
    pub fn decode_audio(
        &mut self,
        track: usize,
        index: u32,
        out: &mut AudioFrame,
    ) -> Result<usize, Error> {
        out.samples = 0;
        out.data.clear();
        let layout = self.load_audio(index)?;
        let Some(record) = layout
            .audio
            .get(track)
            .filter(|range| !range.is_empty())
            .cloned()
        else {
            return Ok(0);
        };
        let channels = self
            .info
            .tracks
            .get(track)
            .map_or(0, |track| usize::from(track.channels));
        let Self {
            audio_packet,
            audio,
            audio_scratch,
            ..
        } = self;
        let decoder = audio
            .get_mut(track)
            .and_then(Option::as_mut)
            .ok_or(Error::NoSuchTrack(track))?;
        // Anything the previous record left behind belongs to this track's
        // stream, so it is handed over before the next record is sent.
        drain_audio(decoder, audio_scratch, channels, out)?;
        decoder.send(&audio_packet[record])?;
        drain_audio(decoder, audio_scratch, channels, out)?;
        Ok(out.samples)
    }

    /// The sample count the container claims for one record, which the decoder
    /// has to agree with for the track to stay aligned.
    pub fn declared_samples(&self, track: usize, record: &[u8]) -> Option<u32> {
        let bytes = record.get(..4)?;
        let decoded = u32::from_le_bytes(bytes.try_into().ok()?);
        let channels = self.info.tracks.get(track)?.channels;
        Some(decoded / u32::from(channels))
    }
}

/// Moves every decoded frame the track still holds into `out`.
fn drain_audio(
    decoder: &mut AudioDecoder,
    scratch: &mut AudioFrame,
    channels: usize,
    out: &mut AudioFrame,
) -> Result<(), Error> {
    while decoder.receive(scratch)? {
        out.samples += scratch.samples;
        out.channels = channels;
        out.data.extend_from_slice(&scratch.data);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn frame_at_lands_on_the_frame_the_clock_reached() {
        let info = Info {
            width: 2,
            height: 2,
            frame_count: 100,
            rate: Some(30.0),
            tracks: Vec::new(),
        };
        assert_eq!(info.frame_at(std::time::Duration::ZERO), 0);
        assert_eq!(info.frame_at(std::time::Duration::from_secs(1)), 30);
        // An instant inside a frame belongs to the frame that follows it.
        assert_eq!(info.frame_at(std::time::Duration::from_millis(1010)), 31);
        // The last frame bounds the answer.
        assert_eq!(info.frame_at(std::time::Duration::from_secs(60)), 99);
        let no_rate = Info { rate: None, ..info };
        assert_eq!(no_rate.frame_at(std::time::Duration::from_secs(5)), 0);
    }

    /// Three frames: only frame 0 is marked independent, the others are not.
    fn payload() -> Vec<u8> {
        let table_end = 0x30 + (3 + 1) * 4;
        let end = table_end + 3 * 4;
        let mut bytes = vec![0u8; end];
        bytes[..4].copy_from_slice(b"KB2n");
        let put = |bytes: &mut [u8], at: usize, value: u32| {
            bytes[at..at + 4].copy_from_slice(&value.to_le_bytes())
        };
        put(&mut bytes, 0x08, 3);
        put(&mut bytes, 0x14, 16);
        put(&mut bytes, 0x18, 16);
        put(&mut bytes, 0x1C, 30);
        put(&mut bytes, 0x20, 1);
        put(&mut bytes, 0x30, table_end as u32 | 1);
        put(&mut bytes, 0x34, (table_end + 4) as u32);
        put(&mut bytes, 0x38, (table_end + 8) as u32);
        put(&mut bytes, 0x3C, end as u32);
        bytes
    }

    #[test]
    fn a_seek_starts_at_the_closest_independent_frame() {
        let payload = payload();
        let container = Container::parse(&payload, &Limits::default()).expect("parses");
        assert_eq!(seek_start(&container, 0), 0);
        assert_eq!(seek_start(&container, 1), 0);
        assert_eq!(seek_start(&container, 2), 0);
    }

    #[test]
    fn a_past_end_target_clamps_to_the_last_frame() {
        let payload = payload();
        let container = Container::parse(&payload, &Limits::default()).expect("parses");
        assert_eq!(seek_start(&container, 99), 0);
    }

    #[test]
    fn a_file_payload_reads_the_same_bytes_as_a_slice() {
        use std::io::{Seek, SeekFrom, Write};

        let bytes = payload();
        let mut file = tempfile::tempfile().expect("tempfile");
        file.write_all(&bytes).expect("write");
        file.flush().expect("flush");
        file.seek(SeekFrom::Start(0)).expect("rewind");
        let mut from_file = Payload::from_file(file).expect("payload");
        let mut from_memory = Payload::from_slice(&bytes);
        assert_eq!(Payload::len(&from_file), bytes.len() as u64);
        assert_eq!(Payload::len(&from_memory), bytes.len() as u64);

        let mut file_bytes = [0u8; 24];
        let mut memory_bytes = [0u8; 24];
        from_file.read_exact_at(4, &mut file_bytes).expect("read");
        from_memory
            .read_exact_at(4, &mut memory_bytes)
            .expect("read");
        assert_eq!(file_bytes, memory_bytes);
        // A read past the end fails instead of returning a short read.
        assert!(
            from_file
                .read_exact_at(bytes.len() as u64 - 2, &mut [0u8; 8])
                .is_err()
        );
    }
}
