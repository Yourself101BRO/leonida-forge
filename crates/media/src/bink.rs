//! Bink video playback: container packets, decoder state and seeking.
//!
//! The session owns the decoder and the container view, and is driven one frame
//! at a time by the caller. It holds no window, no device and no thread, so the
//! desktop can run it on a worker and tests can step it directly.

use std::fmt;

use lforge_bink2::{AudioConfig, AudioDecoder, VideoConfig, VideoDecoder, VideoFrame};
use lforge_rage9::kb2::{AudioTrack, Container, FrameParts, Limits};

/// Where a seek starts decoding, in order to reach `target`.
///
/// A frame that does not depend on the previous one can be decoded on its own,
/// so the search walks back to the closest such frame and never past the first.
pub fn seek_start(container: &Container<'_>, target: u32) -> u32 {
    let target = target.min(container.frame_count().saturating_sub(1));
    let mut index = target;
    while index > 0 && !container.is_independent(index) {
        index -= 1;
    }
    index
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
}

/// A decoding session over one payload.
pub struct Movie<'a> {
    container: Container<'a>,
    info: Info,
    video: VideoDecoder,
    audio: Vec<Option<AudioDecoder>>,
    /// Receives one audio frame at a time before it is appended to the caller's
    /// buffer.
    audio_scratch: lforge_bink2::AudioFrame,
    /// Index the decoder is positioned to produce next.
    next: u32,
    /// Threads the video decoder was opened with, reused when it is reset.
    threads: usize,
}

impl<'a> Movie<'a> {
    /// Opens the container and the decoders named by its header.
    ///
    /// An audio track whose decoder cannot open is kept as `None` so the video
    /// still plays; [`Movie::audio_unavailable`] reports which ones.
    pub fn open(bytes: &'a [u8], limits: &Limits) -> Result<Self, Error> {
        Self::open_with_threads(bytes, limits, 1)
    }

    /// Opens the movie with an explicit limit on decoder threads.
    ///
    /// The Bink decoder is asked for `threads` and uses what it supports; one
    /// keeps decoding on the calling thread.
    pub fn open_with_threads(
        bytes: &'a [u8],
        limits: &Limits,
        threads: usize,
    ) -> Result<Self, Error> {
        let container = Container::parse(bytes, limits)?;
        let header = container.header();
        let video = VideoDecoder::open(&VideoConfig {
            width: header.width,
            height: header.height,
            codec_tag: header.codec_tag,
            extradata: header.extradata,
            threads,
        })?;
        let mut audio = Vec::with_capacity(container.audio_tracks().len());
        for track in container.audio_tracks() {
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
            tracks: container.audio_tracks().to_vec(),
        };
        Ok(Self {
            container,
            info,
            video,
            audio,
            audio_scratch: lforge_bink2::AudioFrame::default(),
            next: 0,
            threads,
        })
    }

    pub fn info(&self) -> &Info {
        &self.info
    }

    /// Packets of one frame, without decoding.
    pub fn frame(&self, index: u32) -> Result<FrameParts<'a>, Error> {
        Ok(self.container.frame(index)?)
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

    /// Decodes frame `next` into `out`. The caller must advance in order; use
    /// [`Movie::seek`] to jump.
    pub fn decode_next(&mut self, out: &mut VideoFrame) -> Result<u32, Error> {
        let index = self.next;
        let parts = self.frame(index)?;
        self.video.send(parts.video, parts.independent)?;
        if !self.video.receive(out)? {
            return Err(Error::NoFrame(index));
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
        let start = seek_start(&self.container, target);
        self.reset_video()?;
        for index in start..target {
            let parts = self.frame(index)?;
            self.video.send(parts.video, parts.independent)?;
            let _ = self.video.receive(scratch)?;
        }
        self.next = target;
        Ok(target)
    }

    fn reset_video(&mut self) -> Result<(), Error> {
        let header = *self.container.header();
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
        out: &mut lforge_bink2::AudioFrame,
    ) -> Result<usize, Error> {
        out.samples = 0;
        out.data.clear();
        let parts = self.frame(index)?;
        let record = parts.audio.get(track).copied().unwrap_or(&[]);
        if record.is_empty() {
            return Ok(0);
        }
        // Anything the previous record left behind belongs to this track's
        // stream, so it is handed over before the next record is sent.
        self.drain_audio(track, out)?;
        let Self { audio, .. } = self;
        let decoder = audio
            .get_mut(track)
            .and_then(Option::as_mut)
            .ok_or(Error::NoSuchTrack(track))?;
        decoder.send(record)?;
        self.drain_audio(track, out)?;
        Ok(out.samples)
    }

    /// Moves every decoded frame the track still holds into `out`.
    fn drain_audio(
        &mut self,
        track: usize,
        out: &mut lforge_bink2::AudioFrame,
    ) -> Result<(), Error> {
        let channels = self
            .info
            .tracks
            .get(track)
            .map_or(0, |track| usize::from(track.channels));
        let Self {
            audio,
            audio_scratch,
            ..
        } = self;
        let decoder = audio
            .get_mut(track)
            .and_then(Option::as_mut)
            .ok_or(Error::NoSuchTrack(track))?;
        while decoder.receive(audio_scratch)? {
            out.samples += audio_scratch.samples;
            out.channels = channels;
            out.data.extend_from_slice(&audio_scratch.data);
        }
        Ok(())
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

#[cfg(test)]
mod tests {
    use super::*;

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
}
