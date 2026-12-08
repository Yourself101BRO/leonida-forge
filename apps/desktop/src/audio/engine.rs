//! The playback pump: decode, convert, resample, place and queue.
//!
//! The engine owns the decoder, the converter, the queue producer and the
//! device handle. It is driven one step at a time, so a test can advance it
//! with a stand-in device and assert on the transport, the clock and the
//! samples that reach the device. Nothing here depends on a window or on GPUI.

use std::sync::Arc;
use std::time::{Duration, Instant};

use lforge_media::{Decoder, Resampler, Stream};

use super::device::Sink;
use super::mapping::map;

/// What the transport is doing.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Transport {
    /// Looking for an output device.
    Connecting,
    Stopped,
    Playing,
    Paused,
    Ended,
}

impl Transport {
    pub fn label(&self) -> &'static str {
        match self {
            Transport::Connecting => "Opening the output device",
            Transport::Stopped => "Stopped",
            Transport::Playing => "Playing",
            Transport::Paused => "Paused",
            Transport::Ended => "Ended",
        }
    }
}

/// What the window shows.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Status {
    pub transport: Transport,
    /// Source frames played, in the stream's own rate.
    pub position: u64,
    pub total: u64,
    pub selected: usize,
    /// Device description, empty until a device is open.
    pub device: String,
    /// True when the device rate differs from the stream's.
    pub converted: bool,
    pub device_rate: u32,
    pub device_channels: u16,
    pub stream_rate: u32,
    pub stream_channels: u16,
    /// The last thing the user needs to know, if anything.
    pub message: Option<String>,
    pub underruns: u64,
}

/// One request from the window.
#[derive(Clone, Copy, PartialEq, Debug)]
pub enum Command {
    Play,
    Pause,
    Stop,
    Seek(u64),
    Select(usize),
    Volume(f32),
    Mute(bool),
}

/// Opens devices. A test supplies a stand-in; the app supplies the cpal host.
pub trait Backend {
    fn open(&mut self, stream_rate: u32) -> Result<Box<dyn Sink>, String>;
    /// Identity of the default device right now, so a change can be noticed.
    fn default_device(&mut self) -> Option<String>;
}

pub struct Engine {
    bytes: Arc<Vec<u8>>,
    streams: Vec<Stream>,
    selected: usize,
    decoder: Decoder,
    resampler: Resampler,
    sink: Option<Box<dyn Sink>>,
    backend: Box<dyn Backend>,
    transport: Transport,
    /// Source frame the device counter is measured from.
    base: u64,
    message: Option<String>,
    volume: f32,
    muted: bool,
    /// The converter's tail has been queued.
    drained: bool,
    /// When to try opening a device again.
    retry_at: Option<Instant>,
    /// A stream that was playing when its device went away resumes on the
    /// next device; one that was paused does not.
    resume_after_open: bool,
    retry_delay: Duration,
    last_device_check: Instant,
    underruns: u64,
    scratch_samples: Vec<i16>,
    scratch_source: Vec<f32>,
    scratch_rate: Vec<f32>,
    scratch_device: Vec<f32>,
    /// Converted frames the queue refused. They are handed over on the next
    /// step, so a full queue delays audio instead of discarding it.
    pending: Vec<f32>,
}

impl Engine {
    pub fn new(
        bytes: Arc<Vec<u8>>,
        streams: Vec<Stream>,
        selected: usize,
        backend: Box<dyn Backend>,
    ) -> Result<Self, String> {
        let stream = streams
            .get(selected)
            .ok_or_else(|| format!("the container has no stream {selected}"))?;
        let decoder = Decoder::new(&bytes, stream).map_err(|err| err.to_string())?;
        let resampler = Resampler::new(stream.sample_rate, stream.sample_rate, stream.channels);
        Ok(Self {
            bytes,
            streams,
            selected,
            decoder,
            resampler,
            sink: None,
            backend,
            transport: Transport::Connecting,
            base: 0,
            message: None,
            volume: 1.0,
            muted: false,
            drained: false,
            retry_at: None,
            resume_after_open: false,
            retry_delay: Duration::from_millis(250),
            last_device_check: Instant::now(),
            underruns: 0,
            scratch_samples: Vec::new(),
            scratch_source: Vec::new(),
            scratch_rate: Vec::new(),
            scratch_device: Vec::new(),
            pending: Vec::new(),
        })
    }

    pub fn stream(&self) -> &Stream {
        &self.streams[self.selected]
    }

    pub fn total_frames(&self) -> u64 {
        self.stream().frames
    }

    /// Whether audio is currently being fed to the device.
    pub fn is_running(&self) -> bool {
        self.transport == Transport::Playing && !self.drained
    }

    /// Source frames played: the device counter scaled from the device rate.
    pub fn position(&self) -> u64 {
        let Some(sink) = &self.sink else {
            return self.base;
        };
        let played = sink.played();
        let device_rate = u64::from(sink.rate().max(1));
        let source_rate = u64::from(self.stream().sample_rate.max(1));
        let source = played.saturating_mul(source_rate) / device_rate;
        (self.base + source).min(self.total_frames().max(self.base))
    }

    pub fn status(&self) -> Status {
        let stream = self.stream();
        let (device, converted, device_rate, device_channels) = match &self.sink {
            Some(sink) => (
                describe(sink.as_ref()),
                sink.rate() != stream.sample_rate,
                sink.rate(),
                sink.channels(),
            ),
            None => (String::new(), false, 0, 0),
        };
        Status {
            transport: self.transport,
            position: self.position(),
            total: self.total_frames(),
            selected: self.selected,
            device,
            converted,
            device_rate,
            device_channels,
            stream_rate: stream.sample_rate,
            stream_channels: stream.channels,
            message: self.message.clone(),
            underruns: self.underruns,
        }
    }

    pub fn set_volume(&mut self, volume: f32) {
        self.volume = volume.clamp(0.0, 1.0);
        if let Some(sink) = &self.sink {
            sink.set_volume(self.volume);
        }
    }

    pub fn set_muted(&mut self, muted: bool) {
        self.muted = muted;
        if let Some(sink) = &self.sink {
            sink.set_muted(muted);
        }
    }

    /// Applies one request. Returns whether the visible state changed.
    pub fn apply(&mut self, command: Command) -> bool {
        match command {
            Command::Play => self.play(),
            Command::Pause => self.pause(),
            Command::Stop => {
                self.stop();
                true
            }
            Command::Seek(frame) => {
                self.seek(frame);
                true
            }
            Command::Select(index) => self.select(index),
            Command::Volume(volume) => {
                self.set_volume(volume);
                true
            }
            Command::Mute(muted) => {
                self.set_muted(muted);
                true
            }
        }
    }

    fn play(&mut self) -> bool {
        if self.transport == Transport::Playing {
            return false;
        }
        let total = self.total_frames();
        if total == 0 {
            self.message = Some("this stream carries no frames".to_string());
            return true;
        }
        if self.position() >= total {
            self.seek(0);
        }
        self.transport = if self.sink.is_some() {
            Transport::Playing
        } else {
            Transport::Connecting
        };
        if let Some(sink) = &self.sink {
            sink.set_playing(true);
        }
        self.message = None;
        true
    }

    fn pause(&mut self) -> bool {
        if self.transport != Transport::Playing {
            return false;
        }
        if let Some(sink) = &self.sink {
            sink.set_playing(false);
        }
        self.transport = Transport::Paused;
        true
    }

    fn stop(&mut self) {
        if let Some(sink) = &self.sink {
            sink.set_playing(false);
            sink.clear();
            sink.reset_played();
        }
        self.decoder.seek(0);
        self.resampler.reset();
        self.pending.clear();
        self.drained = false;
        self.base = 0;
        self.transport = if self.sink.is_some() {
            Transport::Stopped
        } else {
            Transport::Connecting
        };
    }

    fn seek(&mut self, frame: u64) {
        let frame = frame.min(self.total_frames());
        self.decoder.seek(frame);
        self.resampler.reset();
        self.pending.clear();
        self.drained = false;
        self.base = frame;
        if let Some(sink) = &self.sink {
            sink.clear();
            sink.reset_played();
        }
        if self.transport == Transport::Ended {
            self.transport = Transport::Paused;
        }
    }

    fn select(&mut self, index: usize) -> bool {
        if index >= self.streams.len() || index == self.selected {
            return false;
        }
        let resume = self.transport == Transport::Playing;
        self.selected = index;
        let stream = self.stream().clone();
        match Decoder::new(&self.bytes, &stream) {
            Ok(decoder) => self.decoder = decoder,
            Err(err) => {
                self.message = Some(err.to_string());
                self.transport = Transport::Stopped;
                return true;
            }
        }
        let device_rate = self
            .sink
            .as_ref()
            .map_or(stream.sample_rate, |sink| sink.rate());
        self.resampler = Resampler::new(stream.sample_rate, device_rate, stream.channels.max(1));
        self.pending.clear();
        self.base = 0;
        self.drained = false;
        self.message = None;
        if let Some(sink) = &self.sink {
            sink.clear();
            sink.reset_played();
            // A paused stream stays paused; a playing one keeps playing.
            sink.set_playing(resume);
        }
        self.transport = if resume {
            Transport::Playing
        } else if self.sink.is_some() {
            Transport::Stopped
        } else {
            Transport::Connecting
        };
        true
    }

    /// Advances the engine once. Returns whether the visible state changed.
    pub fn poll(&mut self) -> bool {
        let mut changed = false;
        if self.sink.is_none() {
            changed |= self.try_open();
        }
        if let Some(reason) = self.sink.as_ref().and_then(|sink| sink.lost()) {
            log::warn!("audio device stopped: {reason}");
            self.message = Some(format!("the output device stopped: {reason}"));
            // The counter belongs to the stream that stopped, so the position
            // it reached becomes the new base for the next device.
            let position = self.position();
            self.base = position;
            self.resume_after_open = self.transport == Transport::Playing;
            self.sink = None;
            self.pending.clear();
            self.drained = false;
            self.retry_at = Some(Instant::now());
            self.retry_delay = Duration::from_millis(250);
            self.transport = Transport::Connecting;
            changed = true;
        }
        if let Some(mut sink) = self.sink.take() {
            if self.transport == Transport::Playing {
                if let Err(reason) = self.pump(sink.as_mut()) {
                    self.sink = Some(sink);
                    self.message = Some(reason);
                    self.transport = Transport::Stopped;
                    if let Some(sink) = &self.sink {
                        sink.set_playing(false);
                    }
                    return true;
                }
                if self.drained && self.pending.is_empty() && sink.queued() == 0 {
                    sink.set_playing(false);
                    self.transport = Transport::Ended;
                    self.base = self.total_frames();
                    changed = true;
                }
            }
            self.sink = Some(sink);
            changed |= self.check_device_identity();
        }
        changed
    }

    /// Opens a device when none is open and the retry delay has passed.
    fn try_open(&mut self) -> bool {
        let now = Instant::now();
        if let Some(at) = self.retry_at
            && now < at
        {
            return false;
        }
        let stream_rate = self.stream().sample_rate.max(1);
        match self.backend.open(stream_rate) {
            Ok(sink) => {
                sink.set_volume(self.volume);
                sink.set_muted(self.muted);
                let resuming = std::mem::take(&mut self.resume_after_open);
                self.resampler =
                    Resampler::new(stream_rate, sink.rate(), self.stream().channels.max(1));
                self.resampler.reset();
                self.pending.clear();
                self.drained = false;
                sink.reset_played();
                sink.set_playing(resuming);
                self.transport = if resuming {
                    Transport::Playing
                } else {
                    Transport::Stopped
                };
                self.sink = Some(sink);
                self.retry_at = None;
                self.retry_delay = Duration::from_millis(250);
                self.message = None;
                self.last_device_check = now;
                true
            }
            Err(reason) => {
                let changed = self.message.as_deref() != Some(reason.as_str());
                self.message = Some(reason);
                self.transport = Transport::Connecting;
                self.retry_at = Some(now + self.retry_delay);
                self.retry_delay = (self.retry_delay * 2).min(Duration::from_secs(2));
                changed
            }
        }
    }

    /// Notices that the default device changed and hands over to it.
    fn check_device_identity(&mut self) -> bool {
        let now = Instant::now();
        if now.duration_since(self.last_device_check) < Duration::from_secs(1) {
            return false;
        }
        self.last_device_check = now;
        let Some(default) = self.backend.default_device() else {
            return false;
        };
        let current = self.sink.as_ref().map(|sink| sink.id().to_string());
        if current.as_deref() == Some(default.as_str()) {
            return false;
        }
        // Keep the position, drop the old stream and let the next poll open
        // the new default device.
        let position = self.position();
        self.base = position;
        self.resume_after_open = self.transport == Transport::Playing;
        self.sink = None;
        self.pending.clear();
        self.drained = false;
        self.retry_at = Some(now);
        self.transport = Transport::Connecting;
        self.message = Some("the default output device changed".to_string());
        true
    }

    /// Fills the queue. Returns a reason the stream cannot be read.
    fn pump(&mut self, sink: &mut dyn Sink) -> Result<(), String> {
        let device_channels = usize::from(sink.channels().max(1));
        // Half the queue: enough to ride out a slow step, short enough that a
        // seek never plays stale audio. A target above the capacity would keep
        // the queue permanently full and stall the feed.
        let target = (sink.capacity() / 2).max(device_channels);
        loop {
            if !self.pending.is_empty() {
                let accepted = sink.push(&self.pending);
                self.pending
                    .drain(..(accepted * device_channels).min(self.pending.len()));
                if !self.pending.is_empty() {
                    // The queue is full; the rest goes out on the next step.
                    return Ok(());
                }
                continue;
            }
            if self.drained || sink.queued() >= target {
                return Ok(());
            }
            let stream_channels = self.stream().channels.max(1);
            let frames = self
                .decoder
                .decode_next(&mut self.scratch_samples)
                .map_err(|err| err.to_string())?;
            self.scratch_device.clear();
            if frames == 0 {
                self.scratch_rate.clear();
                self.resampler.flush(&mut self.scratch_rate);
                map(
                    &self.scratch_rate,
                    stream_channels,
                    sink.channels(),
                    &mut self.scratch_device,
                )?;
                self.drained = true;
            } else {
                self.scratch_source.clear();
                self.scratch_source.extend(
                    self.scratch_samples
                        .iter()
                        .map(|s| f32::from(*s) / 32_768.0),
                );
                self.scratch_rate.clear();
                self.resampler
                    .process(&self.scratch_source, &mut self.scratch_rate);
                map(
                    &self.scratch_rate,
                    stream_channels,
                    sink.channels(),
                    &mut self.scratch_device,
                )?;
            }
            let accepted = sink.push(&self.scratch_device);
            let taken = (accepted * device_channels).min(self.scratch_device.len());
            if taken < self.scratch_device.len() {
                self.pending
                    .extend_from_slice(&self.scratch_device[taken..]);
            }
            if accepted == 0 && self.pending.is_empty() {
                // Nothing fits and nothing is held; the queue is full.
                return Ok(());
            }
        }
    }
}

fn describe(sink: &dyn Sink) -> String {
    if sink.channels() == 0 {
        return sink.name().to_string();
    }
    format!(
        "{} · {} Hz · {} channel{}",
        sink.name(),
        sink.rate(),
        sink.channels(),
        if sink.channels() == 1 { "" } else { "s" }
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    /// A stand-in device that consumes frames only when the test says so.
    #[derive(Default)]
    struct FakeSink {
        rate: u32,
        channels: u16,
        /// Frame capacity, like the real queue's.
        capacity: usize,
        frames: Mutex<Vec<f32>>,
        played: Mutex<u64>,
        playing: Mutex<bool>,
        lost: Mutex<Option<String>>,
        /// Successful opens this handle was handed to.
        opens: Mutex<u32>,
    }

    impl FakeSink {
        fn new(rate: u32, channels: u16) -> Arc<Self> {
            Arc::new(Self {
                rate,
                channels,
                capacity: super::super::device::QUEUE_FRAMES,
                ..Self::default()
            })
        }

        /// Consumes `frames` frames, as the device callback would: nothing is
        /// taken while the stream is not playing.
        fn drain(&self, frames: usize) {
            if !self.is_playing() {
                return;
            }
            let mut queue = self.frames.lock().unwrap();
            let channels = usize::from(self.channels);
            let take = (frames * channels).min(queue.len());
            queue.drain(..take);
            *self.played.lock().unwrap() += (take / channels) as u64;
        }

        fn samples(&self) -> Vec<f32> {
            self.frames.lock().unwrap().clone()
        }

        fn is_playing(&self) -> bool {
            *self.playing.lock().unwrap()
        }

        fn breaks(&self, reason: &str) {
            *self.lost.lock().unwrap() = Some(reason.to_string());
        }
    }

    impl Sink for Arc<FakeSink> {
        fn rate(&self) -> u32 {
            self.rate
        }
        fn channels(&self) -> u16 {
            self.channels
        }
        fn name(&self) -> &str {
            "stand-in"
        }
        fn id(&self) -> &str {
            "stand-in"
        }
        fn push(&self, frames: &[f32]) -> usize {
            let channels = usize::from(self.channels.max(1));
            let mut queue = self.frames.lock().unwrap();
            let room = self.capacity.saturating_sub(queue.len() / channels);
            let accept = (frames.len() / channels).min(room) * channels;
            queue.extend_from_slice(&frames[..accept]);
            accept / channels
        }
        fn queued(&self) -> usize {
            self.frames.lock().unwrap().len() / usize::from(self.channels.max(1))
        }
        fn capacity(&self) -> usize {
            self.capacity
        }
        fn played(&self) -> u64 {
            *self.played.lock().unwrap()
        }
        fn underruns(&self) -> u64 {
            0
        }
        fn reset_played(&self) {
            *self.played.lock().unwrap() = 0;
        }
        fn set_playing(&self, playing: bool) {
            *self.playing.lock().unwrap() = playing;
        }
        fn set_volume(&self, _: f32) {}
        fn set_muted(&self, _: bool) {}
        fn clear(&self) {
            self.frames.lock().unwrap().clear();
        }
        fn lost(&self) -> Option<String> {
            self.lost.lock().unwrap().clone()
        }
    }

    struct FakeBackend {
        sink: Arc<FakeSink>,
        fail: bool,
    }

    impl Backend for FakeBackend {
        fn open(&mut self, _stream_rate: u32) -> Result<Box<dyn Sink>, String> {
            if self.fail {
                return Err("no output device is available".to_string());
            }
            *self.sink.opens.lock().unwrap() += 1;
            // A reopened device is a new stream: the old failure no longer
            // applies to it.
            *self.sink.lost.lock().unwrap() = None;
            Ok(Box::new(Arc::clone(&self.sink)))
        }
        fn default_device(&mut self) -> Option<String> {
            Some("stand-in".to_string())
        }
    }

    struct Fixture {
        engine: Engine,
        sink: Arc<FakeSink>,
    }

    fn sink_of_fixture(bytes: Vec<u8>, rate: u32, channels: u16) -> Fixture {
        let bytes = Arc::new(bytes);
        let bank = lforge_media::Bank::open(&bytes).unwrap();
        let sink = FakeSink::new(rate, channels);
        let backend = Box::new(FakeBackend {
            sink: Arc::clone(&sink),
            fail: false,
        });
        let engine = Engine::new(bytes, bank.streams().to_vec(), 0, backend).unwrap();
        Fixture { engine, sink }
    }

    /// A mono bank on a device of the given rate and channel count.
    fn mono_fixture(rate: u32, channels: u16) -> Fixture {
        sink_of_fixture(crate::audio::fixtures::mono_bank(2), rate, channels)
    }

    /// A two-packet mono stream of 20 ms silence frames, on a device of the
    /// given rate and channel count.
    fn fixture(rate: u32, channels: u16) -> Fixture {
        sink_of_fixture(crate::audio::fixtures::silent_bank(2), rate, channels)
    }

    /// A long stream: two hundred 20 ms frames, so device frames far outrun the
    /// stream's own length in the rate tests.
    fn long_fixture(rate: u32, channels: u16) -> Fixture {
        sink_of_fixture(crate::audio::fixtures::silent_bank(200), rate, channels)
    }

    /// Two streams in one bank, for stream selection.
    fn pair_fixture(rate: u32, channels: u16) -> Fixture {
        sink_of_fixture(crate::audio::fixtures::pair_bank(2), rate, channels)
    }

    #[test]
    fn opening_reports_the_device_and_the_conversion() {
        let mut f = fixture(44_100, 2);
        assert!(f.engine.poll());
        let status = f.engine.status();
        assert_eq!(status.transport, Transport::Stopped);
        assert!(status.converted, "48 kHz onto 44.1 kHz converts");
        assert_eq!(status.device_rate, 44_100);
        assert_eq!(status.stream_rate, 48_000);
        assert!(status.device.contains("44100"), "{}", status.device);
    }

    #[test]
    fn a_device_at_the_stream_rate_needs_no_conversion() {
        let mut f = fixture(48_000, 2);
        f.engine.poll();
        assert!(!f.engine.status().converted);
    }

    #[test]
    fn no_device_leaves_the_stream_selected_and_retries() {
        let bytes = Arc::new(crate::audio::fixtures::silent_bank(2));
        let bank = lforge_media::Bank::open(&bytes).unwrap();
        let backend = Box::new(FakeBackend {
            sink: FakeSink::new(48_000, 2),
            fail: true,
        });
        let mut engine = Engine::new(bytes, bank.streams().to_vec(), 0, backend).unwrap();
        assert!(engine.poll());
        let status = engine.status();
        assert_eq!(status.transport, Transport::Connecting);
        assert_eq!(status.total, 1_920);
        assert_eq!(
            status.message.as_deref(),
            Some("no output device is available")
        );
        assert!(engine.apply(Command::Play));
        assert_eq!(engine.status().transport, Transport::Connecting);
    }

    #[test]
    fn playing_advances_the_clock_only_as_frames_are_taken() {
        let mut f = fixture(48_000, 2);
        f.engine.poll();
        f.engine.apply(Command::Play);
        f.engine.poll();
        assert_eq!(f.engine.position(), 0, "queued audio has not played");
        f.sink.drain(480);
        assert_eq!(f.engine.position(), 480);
        f.engine.apply(Command::Pause);
        let paused = f.engine.position();
        f.sink.drain(480);
        assert_eq!(f.engine.position(), paused, "a pause does not advance");
    }

    #[test]
    fn the_clock_follows_the_source_rate_not_the_device_rate() {
        let mut f = long_fixture(96_000, 2);
        f.engine.poll();
        f.engine.apply(Command::Play);
        f.engine.poll();
        // Half a second of device frames at 96 kHz is half a second of source
        // frames at 48 kHz, however many steps it takes to get them out.
        let mut drained = 0;
        while drained < 48_000 {
            let take = f.sink.queued().min(4_096).min(48_000 - drained);
            if take == 0 {
                f.engine.poll();
                continue;
            }
            f.sink.drain(take);
            drained += take;
            f.engine.poll();
        }
        assert_eq!(f.engine.position(), 24_000);
    }

    #[test]
    fn a_full_queue_delays_audio_instead_of_dropping_it() {
        // The stream holds 192,000 source frames, eight times the queue.
        let mut f = long_fixture(48_000, 2);
        f.engine.poll();
        f.engine.apply(Command::Play);
        let mut delivered = 0u64;
        for _ in 0..400 {
            let take = f.sink.queued().min(4_096);
            if take > 0 {
                f.sink.drain(take);
                delivered += take as u64;
            }
            f.engine.poll();
            if f.engine.status().transport == Transport::Ended {
                break;
            }
        }
        assert_eq!(f.engine.status().transport, Transport::Ended);
        assert_eq!(delivered, 192_000, "every source frame reached the device");
        assert_eq!(f.engine.position(), 192_000);
    }

    #[test]
    fn seeking_clears_stale_audio_and_restarts_the_clock() {
        let mut f = fixture(48_000, 2);
        f.engine.poll();
        f.engine.apply(Command::Play);
        f.engine.poll();
        f.sink.drain(100);
        assert_eq!(f.engine.position(), 100);
        f.engine.apply(Command::Seek(1_000));
        assert_eq!(f.engine.position(), 1_000);
        assert_eq!(f.sink.queued(), 0, "stale audio is dropped");
        assert_eq!(f.sink.played(), 0, "the counter restarts at the seek");
    }

    #[test]
    fn the_stream_ends_after_the_queue_drains() {
        let mut f = fixture(48_000, 2);
        f.engine.poll();
        f.engine.apply(Command::Play);
        for _ in 0..10 {
            f.sink.drain(10_000);
            f.engine.poll();
        }
        assert_eq!(f.engine.status().transport, Transport::Ended);
        assert_eq!(f.engine.position(), 1_920);
    }

    #[test]
    fn play_after_the_end_restarts_from_the_beginning() {
        let mut f = fixture(48_000, 2);
        f.engine.poll();
        f.engine.apply(Command::Play);
        for _ in 0..10 {
            f.sink.drain(10_000);
            f.engine.poll();
        }
        f.engine.apply(Command::Play);
        assert_eq!(f.engine.status().transport, Transport::Playing);
        assert_eq!(f.engine.position(), 0);
    }

    #[test]
    fn a_lost_device_is_reported_and_reopened() {
        let mut f = fixture(48_000, 2);
        f.engine.poll();
        f.engine.apply(Command::Play);
        f.sink.breaks("device removed");
        assert!(f.engine.poll());
        assert_eq!(f.engine.status().transport, Transport::Connecting);
        assert!(
            f.engine
                .status()
                .message
                .as_deref()
                .unwrap_or_default()
                .contains("device removed")
        );
        // The retry delay elapses; the next poll reopens and plays again,
        // because this stream was playing when the device went away.
        f.engine.retry_at = None;
        f.engine.poll();
        assert_eq!(f.engine.status().transport, Transport::Playing);
        assert_eq!(*f.sink.opens.lock().unwrap(), 2);
    }

    #[test]
    fn a_paused_stream_stays_paused_when_the_device_returns() {
        let mut f = fixture(48_000, 2);
        f.engine.poll();
        f.engine.apply(Command::Play);
        f.engine.apply(Command::Pause);
        f.sink.breaks("device removed");
        f.engine.poll();
        f.engine.retry_at = None;
        f.engine.poll();
        assert_eq!(f.engine.status().transport, Transport::Stopped);
        assert!(!f.sink.is_playing(), "paused stays paused");
    }

    #[test]
    fn a_playing_stream_keeps_its_position_across_a_device_change() {
        let mut f = fixture(48_000, 2);
        f.engine.poll();
        f.engine.apply(Command::Play);
        f.engine.poll();
        f.sink.drain(700);
        assert_eq!(f.engine.position(), 700);
        f.sink.breaks("device removed");
        f.engine.poll();
        assert_eq!(f.engine.position(), 700);
        f.engine.retry_at = None;
        f.engine.poll();
        assert_eq!(f.engine.position(), 700, "the position survives the move");
    }

    #[test]
    fn samples_reach_the_device_placed_on_its_channels() {
        let mut f = fixture(48_000, 1);
        f.engine.poll();
        f.engine.apply(Command::Play);
        f.engine.poll();
        let samples = f.sink.samples();
        assert!(!samples.is_empty());
        // A mono device on a mono container keeps one sample per frame.
        assert_eq!(f.sink.queued(), samples.len());
    }

    #[test]
    fn selecting_another_stream_resets_the_clock_and_keeps_transport_intent() {
        let mut f = pair_fixture(48_000, 2);
        f.engine.poll();
        f.engine.apply(Command::Play);
        f.engine.poll();
        f.sink.drain(300);
        assert_eq!(f.engine.position(), 300);
        assert!(f.engine.apply(Command::Select(1)));
        assert_eq!(f.engine.status().selected, 1);
        assert_eq!(f.engine.position(), 0);
        assert_eq!(f.engine.status().transport, Transport::Playing);
    }

    #[test]
    fn selecting_the_stream_already_playing_changes_nothing() {
        let mut f = fixture(48_000, 2);
        f.engine.poll();
        assert!(!f.engine.apply(Command::Select(0)));
        assert!(!f.engine.apply(Command::Select(9)));
    }

    #[test]
    fn playback_reaches_every_channel_of_a_mono_container_on_a_stereo_device() {
        let mut f = mono_fixture(48_000, 2);
        f.engine.poll();
        f.engine.apply(Command::Play);
        f.engine.poll();
        let samples = f.sink.samples();
        assert!(samples.len() >= 2);
        // Mono silence is duplicated, so both channels carry the same value.
        for frame in samples.chunks(2) {
            assert_eq!(frame[0], frame[1]);
        }
    }
}
