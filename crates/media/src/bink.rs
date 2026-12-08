//! Bink video playback: container packets, decoder state and seeking.
//!
//! The session owns the decoder and the container view, and is driven one frame
//! at a time by the caller. It holds no window, no device and no thread, so the
//! desktop can run it on a worker and tests can step it directly.
//!
//! Sound has its own session, [`AudioProducer`]. It decodes the same payload
//! with its own index, cursors and decoders, so audio does not wait for a
//! video decode. The two only share the read-only source, through positional
//! reads on the same file handle, and never a lock held during a decode.

use std::fmt;
use std::sync::Arc;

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
    /// Bytes already in memory, shared so a second reader does not copy them.
    Memory(Arc<Vec<u8>>),
    /// An owned, seekable file. Cloning shares the handle and keeps its own
    /// position, because every read is positional.
    File(lforge_binary::Source),
}

impl Payload {
    /// Copies a slice into an owned payload.
    pub fn from_slice(bytes: &[u8]) -> Self {
        Self::Memory(Arc::new(bytes.to_vec()))
    }

    /// A second reader over the same bytes, without copying a file payload.
    ///
    /// A file source shares the open handle and reads positionally, so the
    /// copy is cheap and the two readers do not disturb each other.
    pub fn duplicate(&self) -> Self {
        match self {
            Self::Memory(bytes) => Self::Memory(Arc::clone(bytes)),
            Self::File(source) => Self::File(source.clone()),
        }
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
            Self::Memory(bytes) => (&mut bytes.as_slice()).read_exact_at(offset, buf),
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

    /// The sample frames the container claims for one record, which the
    /// decoder has to agree with for the track to stay aligned.
    pub fn declared_samples(&self, track: usize, record: &[u8]) -> Option<u32> {
        Self::declared_record_frames(self.info.tracks.get(track)?.channels, record)
    }

    /// The first four bytes of a record hold its decoded size in bytes, which
    /// is a sample-frame count only after dividing by the frame width.
    fn declared_record_frames(channels: u16, record: &[u8]) -> Option<u32> {
        let bytes = record.get(..4)?;
        let decoded = u32::from_le_bytes(bytes.try_into().ok()?);
        Some(declared_frames(channels, decoded) as u32)
    }

    /// A second reader over the same bytes, for an independent audio session.
    ///
    /// Opening the producer on its own thread needs only this, so no decoder
    /// handle ever crosses a thread boundary.
    pub fn duplicate_payload(&self) -> Payload {
        self.payload.duplicate()
    }

    /// An independent audio session over the same payload.
    ///
    /// The producer carries its own index, payload cursor and decoders, so it
    /// can run on its own thread while the video decoder works. Nothing is
    /// copied from the payload and no lock is taken for the lifetime of a
    /// decode: a file payload shares the open handle and every read is
    /// positional.
    pub fn audio_producer(&self) -> Result<AudioProducer, Error> {
        AudioProducer::open(self.payload.duplicate(), self.index.clone())
    }
}

/// The record that contains `sample`, and that record's own start.
///
/// Offsets are cumulative and never decrease; a record that carries no samples
/// has the same start as the one after it, so the search takes the last record
/// whose start is not past the sample.
fn record_at(offsets: &[u64], sample: u64) -> (usize, u64) {
    let first_after = offsets.partition_point(|&offset| offset <= sample);
    let record = first_after
        .saturating_sub(1)
        .min(offsets.len().saturating_sub(2));
    (record, offsets.get(record).copied().unwrap_or(0))
}

/// Sample frames a record's decoded-byte count stands for.
///
/// The leading word counts decoded bytes, not samples: one sample frame is
/// `channels * 2` bytes of `i16`.
fn declared_frames(channels: u16, decoded: u32) -> u64 {
    u64::from(decoded / (u32::from(channels.max(1)) * 2))
}

/// How many records are decoded and discarded before a seek target.
///
/// Bink audio is a lapped transform: a record's first window can depend on the
/// state the previous records built. Resetting the decoder at the target would
/// start that window from silence, so the seek starts a few records earlier
/// and drops their output, exactly as the sequential path would have used
/// them.
const PREROLL_RECORDS: u32 = 2;

/// One decoded audio block, positioned on the track's own sample timeline.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AudioBlock {
    /// Frame whose record produced the block.
    pub frame: u32,
    /// Sample frame the first emitted sample belongs to.
    pub sample: u64,
    /// Sample frames emitted after trimming, per channel.
    pub samples: usize,
    /// Sample frames dropped from the front to honour a seek.
    pub trimmed: u64,
}

impl AudioBlock {
    /// Samples the record decoded before trimming.
    pub fn decoded(&self) -> u64 {
        self.samples as u64 + self.trimmed
    }
}

/// A separate audio decoding session over one payload.
///
/// Records are produced in container order and carry the sample position the
/// container's own record sizes give them. [`AudioProducer::seek`] positions
/// the session at an exact sample frame; the first block it returns starts
/// there, after a short preroll is decoded and trimmed away. That is the only
/// way to honour a seek: the record that contains a time is not the frame that
/// carries it, because a record's samples are cumulative, not frame-aligned.
pub struct AudioProducer {
    index: Index,
    payload: Payload,
    packet: Vec<u8>,
    decoders: Vec<Option<AudioDecoder>>,
    scratch: AudioFrame,
    /// Frame whose record is produced next.
    next: u32,
    /// Sample frame the next decoded sample belongs to.
    emitted: u64,
    /// Sample frames still to drop from the front of the next output.
    trim: u64,
    /// Declared sample offsets per track: `offsets[f]` is the sample frame the
    /// record at frame `f` starts at. Built on the first seek.
    offsets: Vec<Option<Vec<u64>>>,
    /// Declared total sample frames per track, filled with `offsets`.
    declared: Vec<u64>,
    /// Sample frames actually decoded per track.
    decoded: Vec<u64>,
}

impl AudioProducer {
    /// Parses the container and opens the audio decoders.
    ///
    /// This is what an audio thread calls with a duplicated payload, so the
    /// container index is read there and no decoder handle is moved between
    /// threads.
    pub fn from_payload(mut payload: Payload, limits: &Limits) -> Result<Self, Error> {
        let index = Index::parse(&mut payload, limits)?;
        Self::open(payload, index)
    }

    /// Opens a session over the payload, keeping its own decoders.
    pub fn open(payload: Payload, index: Index) -> Result<Self, Error> {
        let header = *index.header();
        let mut decoders = Vec::with_capacity(index.audio_tracks().len());
        for track in index.audio_tracks() {
            let opened = AudioDecoder::open(&AudioConfig {
                dct: track.dct,
                sample_rate: u32::from(track.rate),
                channels: track.channels,
                codec_tag: header.codec_tag,
            })
            .ok();
            decoders.push(opened);
        }
        let tracks = index.audio_tracks().len();
        Ok(Self {
            index,
            payload,
            packet: Vec::new(),
            decoders,
            scratch: AudioFrame::default(),
            next: 0,
            emitted: 0,
            trim: 0,
            offsets: vec![None; tracks],
            declared: vec![0; tracks],
            decoded: vec![0; tracks],
        })
    }

    pub fn tracks(&self) -> &[AudioTrack] {
        self.index.audio_tracks()
    }

    pub fn frame_count(&self) -> u32 {
        self.index.frame_count()
    }

    /// Whether the selected track has a usable decoder.
    pub fn is_available(&self, track: usize) -> bool {
        self.decoders.get(track).is_some_and(Option::is_some)
    }

    /// Sample frames decoded so far for one track.
    pub fn decoded_total(&self, track: usize) -> u64 {
        self.decoded.get(track).copied().unwrap_or(0)
    }

    /// Sample frames the container declares for one track, which is its real
    /// duration on the audio timeline. Building the table reads one record
    /// header per frame, so it is done once per track and cached.
    pub fn declared_total(&mut self, track: usize) -> Result<u64, Error> {
        self.build_offsets(track)?;
        Ok(self.declared.get(track).copied().unwrap_or(0))
    }

    /// Byte range of one track's record inside a frame, and the track's channel
    /// count. An empty range means the frame carries no record for the track.
    fn record_range(
        &mut self,
        track: usize,
        frame: u32,
    ) -> Result<(std::ops::Range<usize>, usize), Error> {
        let extent = self.index.extent(frame)?;
        let len = usize::try_from(extent.len)
            .map_err(|_| Error::Container(kb2::Error::Invalid("frame too large".to_string())))?;
        if self.packet.len() < len {
            self.packet
                .try_reserve_exact(len - self.packet.len())
                .map_err(|err| {
                    Error::Container(kb2::Error::Invalid(format!(
                        "not enough memory for the {len} byte frame: {err}"
                    )))
                })?;
        }
        self.packet.resize(len, 0);
        self.payload.read_exact_at(extent.start, &mut self.packet)?;
        let layout = self.index.frame_layout(extent, &self.packet)?;
        let range = layout.audio.get(track).cloned().unwrap_or(0..0);
        let channels = self
            .index
            .audio_tracks()
            .get(track)
            .map_or(0, |track| usize::from(track.channels));
        Ok((range, channels))
    }

    /// Builds the declared sample-offset table for one track.
    ///
    /// The size is the first four bytes of a record, so a table costs one to
    /// three positional reads per frame and never the frame payload. The table
    /// is the container's own statement of where each record begins, which is
    /// what a seek must follow: the record carrying a frame is not aligned to
    /// that frame, because a record can hold many blocks of samples.
    fn build_offsets(&mut self, track: usize) -> Result<(), Error> {
        if self.offsets.get(track).is_some_and(Option::is_some) {
            return Ok(());
        }
        let tracks = self.index.audio_tracks().len();
        if track >= tracks {
            return Err(Error::NoSuchTrack(track));
        }
        let frames = self.index.frame_count();
        let mut offsets = Vec::with_capacity(frames as usize + 1);
        let mut at = 0u64;
        offsets.push(0);
        let mut header = [0u8; 4];
        for frame in 0..frames {
            let extent = self.index.extent(frame)?;
            let mut cursor = extent.start;
            let end = extent.start + extent.len;
            let mut decoded = 0u32;
            for slot in 0..=track {
                if cursor + 4 > end {
                    return Err(Error::Container(kb2::Error::Invalid(format!(
                        "frame {frame} track {slot} record has no size inside the frame"
                    ))));
                }
                // The four bytes at a record's start are its stored length.
                // The track's own four bytes follow that prefix and hold the
                // decoded size, which is what the timeline is measured in.
                self.payload.read_exact_at(cursor, &mut header)?;
                let size = u32::from_le_bytes(header);
                if cursor + 4 + u64::from(size) > end {
                    return Err(Error::Container(kb2::Error::Invalid(format!(
                        "frame {frame} track {slot} record ends past the frame"
                    ))));
                }
                if slot == track && size >= 4 {
                    self.payload.read_exact_at(cursor + 4, &mut header)?;
                    decoded = u32::from_le_bytes(header);
                }
                cursor += 4 + u64::from(size);
            }
            let channels = self.index.audio_tracks()[track].channels;
            at += declared_frames(channels, decoded);
            offsets.push(at);
        }
        self.declared[track] = at;
        self.offsets[track] = Some(offsets);
        Ok(())
    }

    /// Recreates one track's decoder, which a seek or a track change needs.
    pub fn reset_track(&mut self, track: usize) {
        if track >= self.decoders.len() {
            return;
        }
        let header = *self.index.header();
        let Some(info) = self.index.audio_tracks().get(track).copied() else {
            return;
        };
        self.decoders[track] = AudioDecoder::open(&AudioConfig {
            dct: info.dct,
            sample_rate: u32::from(info.rate),
            channels: info.channels,
            codec_tag: header.codec_tag,
        })
        .ok();
        self.scratch = AudioFrame::default();
    }

    /// Positions the track so the next produced sample is exactly `sample`.
    ///
    /// Returns the sample frame the next block starts at, which is `sample`
    /// unless the request is past the end of the track. A short preroll is
    /// decoded and dropped so a lapped transform starts from the state the
    /// sequential path would have had.
    pub fn seek(&mut self, track: usize, sample: u64) -> Result<u64, Error> {
        let total = self.declared_total(track)?;
        let sample = sample.min(total);
        self.reset_track(track);
        self.trim = 0;
        let frames = self.frame_count();
        let offsets = self
            .offsets
            .get(track)
            .and_then(Option::as_ref)
            .ok_or(Error::NoSuchTrack(track))?;
        // The record that contains the sample. At or past the declared end the
        // position is the last record that starts before it, so its samples
        // beyond the declaration are still decoded instead of truncated.
        let record = if sample < total {
            record_at(offsets, sample).0
        } else {
            offsets
                .partition_point(|&offset| offset < total)
                .saturating_sub(1)
        }
        .min(frames.saturating_sub(1) as usize);
        // Start a few records earlier so the lapped transform has its state.
        let start = record.saturating_sub(PREROLL_RECORDS as usize);
        let base = offsets[start];
        self.next = start as u32;
        self.emitted = base;
        self.trim = sample.saturating_sub(base);
        Ok(sample)
    }

    /// Decodes the next record of one track that carries samples, trimming the
    /// front so the returned block starts on the requested sample.
    ///
    /// Returns `None` once no record is left. The decoder drains every frame a
    /// record produces, so there is no delayed tail beyond the last record.
    pub fn pull(
        &mut self,
        track: usize,
        out: &mut AudioFrame,
    ) -> Result<Option<AudioBlock>, Error> {
        out.samples = 0;
        out.data.clear();
        if !self.is_available(track) {
            return Err(Error::NoSuchTrack(track));
        }
        while self.next < self.frame_count() {
            let frame = self.next;
            let (range, channels) = self.record_range(track, frame)?;
            self.next += 1;
            if range.is_empty() {
                continue;
            }
            let Self {
                packet,
                scratch,
                decoders,
                ..
            } = self;
            let decoder = decoders
                .get_mut(track)
                .and_then(Option::as_mut)
                .ok_or(Error::NoSuchTrack(track))?;
            drain_audio(decoder, scratch, channels, out)?;
            decoder.send(&packet[range])?;
            drain_audio(decoder, scratch, channels, out)?;
            if out.samples == 0 {
                continue;
            }
            let produced = out.samples as u64;
            let start = self.emitted;
            self.emitted += produced;
            self.decoded[track] += produced;
            let drop = self.trim.min(produced) as usize;
            self.trim -= drop as u64;
            if drop > 0 {
                let width = channels.max(1);
                out.data.drain(..drop * width);
                out.samples -= drop;
            }
            if out.samples == 0 {
                continue;
            }
            return Ok(Some(AudioBlock {
                frame,
                sample: start + drop as u64,
                samples: out.samples,
                trimmed: drop as u64,
            }));
        }
        Ok(None)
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

    #[test]
    fn declared_frames_are_sample_frames_not_bytes() {
        // A stereo record of 36,480 sample frames is 36,480 * 2 * 2 bytes.
        assert_eq!(declared_frames(2, 36_480 * 2 * 2), 36_480);
        assert_eq!(declared_frames(1, 1_920 * 2), 1_920);
    }

    #[test]
    fn a_sample_maps_to_the_record_that_contains_it() {
        // Record 0 holds 36,480 frames, then 1,920 each, and record 3 is
        // empty, so it starts where record 2 does.
        let offsets = [0u64, 36_480, 38_400, 38_400, 40_320];
        assert_eq!(record_at(&offsets, 0), (0, 0));
        assert_eq!(record_at(&offsets, 36_479), (0, 0));
        assert_eq!(record_at(&offsets, 36_480), (1, 36_480));
        // Sample 40,319 is the last frame of record 2; an empty record 3 begins
        // at the same sample, so either answer starts the search in the same
        // place and the trim is taken from the cumulative table.
        assert_eq!(record_at(&offsets, 40_319), (3, 38_400));
        // The end of the table is not a record; seek clamps to the total first.
        assert_eq!(record_at(&offsets, 40_320), (3, 38_400));
    }

    #[test]
    fn a_duplicated_payload_shares_its_bytes() {
        let payload = Payload::from_slice(&[1, 2, 3]);
        let copy = payload.duplicate();
        match (&payload, &copy) {
            (Payload::Memory(left), Payload::Memory(right)) => {
                assert!(std::sync::Arc::ptr_eq(left, right));
            }
            _ => panic!("a slice payload stays in memory"),
        }
        assert_eq!(Payload::len(&copy), 3);
    }
}
