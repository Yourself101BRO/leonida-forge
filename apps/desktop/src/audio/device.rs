//! The output device: configuration choice, the callback, and its state.
//!
//! The callback must not block, allocate, decode or take a lock, so it reads a
//! lock-free queue and a handful of atomics and nothing else. Everything that
//! can be slow — decoding, rate conversion, channel mapping — happens on the
//! worker thread that fills the queue.
//!
//! A backend error (device removed, format no longer accepted) is recorded
//! instead of being retried inside the callback; the worker notices, closes the
//! stream and asks for a new device.

use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use crossbeam_queue::ArrayQueue;

use super::negotiate::{Candidate, Choice, Format, choose};

/// Device frames the queue holds. At 48 kHz this is half a second, which is
/// far more than the worker needs and still bounded.
pub const QUEUE_FRAMES: usize = 24_000;

/// Where a stream's samples go. The engine talks to this, so tests can drive
/// it without a physical device.
pub trait Sink {
    /// Sample rate the device consumes, in Hz.
    fn rate(&self) -> u32;
    /// Channels the device consumes.
    fn channels(&self) -> u16;
    /// Name shown to the user.
    fn name(&self) -> &str;
    /// Identity of the device, so a change of default device is noticed.
    fn id(&self) -> &str;
    /// Queue frames, returning how many were accepted. A short return means
    /// the queue is full; the caller keeps the rest for the next call.
    fn push(&self, frames: &[f32]) -> usize;
    /// Frames waiting in the queue.
    fn queued(&self) -> usize;
    /// Frame capacity of the queue.
    fn capacity(&self) -> usize;
    /// Frames the device consumed since the last reset.
    fn played(&self) -> u64;
    /// Frames the device had to fill with silence because the queue ran dry
    /// while the stream was playing.
    fn underruns(&self) -> u64;
    fn reset_played(&self);
    fn set_playing(&self, playing: bool);
    fn set_volume(&self, volume: f32);
    fn set_muted(&self, muted: bool);
    fn clear(&self);
    /// The reason the device stopped working, once it has.
    fn lost(&self) -> Option<String>;
}

/// State shared between the worker and the device callback.
pub struct Shared {
    queue: ArrayQueue<f32>,
    playing: AtomicBool,
    volume: AtomicU32,
    muted: AtomicBool,
    frames_played: AtomicU64,
    underruns: AtomicU64,
    lost: AtomicBool,
    reason: Mutex<Option<String>>,
    channels: u16,
}

impl Shared {
    fn new(channels: u16) -> Self {
        Self {
            queue: ArrayQueue::new(QUEUE_FRAMES * usize::from(channels.max(1))),
            playing: AtomicBool::new(false),
            volume: AtomicU32::new(1.0f32.to_bits()),
            muted: AtomicBool::new(false),
            frames_played: AtomicU64::new(0),
            underruns: AtomicU64::new(0),
            lost: AtomicBool::new(false),
            reason: Mutex::new(None),
            channels: channels.max(1),
        }
    }

    /// Records why the device stopped. Called from the backend's error path,
    /// never from the sample callback.
    fn mark_lost(&self, reason: String) {
        let mut slot = self.reason.lock().unwrap_or_else(|err| err.into_inner());
        if slot.is_none() {
            *slot = Some(reason);
        }
        self.lost.store(true, Ordering::Release);
    }

    /// Frames waiting. The callback and the worker both read it.
    fn queued_frames(&self) -> usize {
        self.queue.len() / usize::from(self.channels)
    }
}

/// One stream this build writes.
trait DeviceSample: Copy + Default {
    /// Converts a unit-scale sample, clipping instead of wrapping.
    fn from_unit(value: f32) -> Self;
}

impl DeviceSample for f32 {
    fn from_unit(value: f32) -> Self {
        value.clamp(-1.0, 1.0)
    }
}

impl DeviceSample for f64 {
    fn from_unit(value: f32) -> Self {
        f64::from(value.clamp(-1.0, 1.0))
    }
}

impl DeviceSample for i16 {
    fn from_unit(value: f32) -> Self {
        // Scaling by 32767 keeps the endpoints representable: -1.0 maps to
        // -32767 rather than wrapping to -32768.
        let scaled = value.clamp(-1.0, 1.0) * 32_767.0;
        scaled.round() as i16
    }
}

impl DeviceSample for i32 {
    fn from_unit(value: f32) -> Self {
        let scaled = f64::from(value.clamp(-1.0, 1.0)) * 2_147_483_647.0;
        scaled.round() as i32
    }
}

impl DeviceSample for i8 {
    fn from_unit(value: f32) -> Self {
        let scaled = value.clamp(-1.0, 1.0) * 127.0;
        scaled.round() as i8
    }
}

impl DeviceSample for u8 {
    fn from_unit(value: f32) -> Self {
        // Unsigned formats are offset binary: silence is the midpoint.
        let scaled = value.clamp(-1.0, 1.0) * 127.0 + 128.0;
        scaled.round().clamp(0.0, 255.0) as u8
    }
}

impl DeviceSample for u16 {
    fn from_unit(value: f32) -> Self {
        let scaled = value.clamp(-1.0, 1.0) * 32_767.0 + 32_768.0;
        scaled.round().clamp(0.0, 65_535.0) as u16
    }
}

/// Fills one callback buffer. Only atomics and the queue are touched.
fn fill<T: DeviceSample>(data: &mut [T], shared: &Shared) {
    let channels = usize::from(shared.channels);
    let playing = shared.playing.load(Ordering::Relaxed);
    let muted = shared.muted.load(Ordering::Relaxed);
    let volume = f32::from_bits(shared.volume.load(Ordering::Relaxed));
    let mut played = 0u64;
    let mut underruns = 0u64;
    for frame in data.chunks_mut(channels) {
        // A frame is taken whole or not at all, so the channels stay aligned
        // even when the queue runs dry in the middle of a callback.
        if !playing {
            for slot in frame.iter_mut() {
                *slot = T::from_unit(0.0);
            }
            continue;
        }
        if shared.queue.len() < channels {
            for slot in frame.iter_mut() {
                *slot = T::from_unit(0.0);
            }
            underruns += 1;
            continue;
        }
        for slot in frame.iter_mut() {
            let value = shared.queue.pop().unwrap_or(0.0);
            let scaled = if muted { 0.0 } else { value * volume };
            *slot = T::from_unit(scaled);
        }
        played += 1;
    }
    if played > 0 {
        shared.frames_played.fetch_add(played, Ordering::Relaxed);
    }
    if underruns > 0 {
        shared.underruns.fetch_add(underruns, Ordering::Relaxed);
    }
}

/// An open output stream.
pub struct Output {
    _stream: cpal::Stream,
    shared: Arc<Shared>,
    name: String,
    choice: Choice,
    device_id: String,
}

impl Output {
    /// Opens the default output device for `stream_rate` where possible.
    pub fn open(stream_rate: u32) -> Result<Self, String> {
        let host = cpal::default_host();
        let device = host
            .default_output_device()
            .ok_or_else(|| "no audio output device is available".to_string())?;
        let name = describe(&device);
        let device_id = device
            .id()
            .map(|id| id.to_string())
            .unwrap_or_else(|_| name.clone());
        let ranges: Vec<cpal::SupportedStreamConfigRange> = device
            .supported_output_configs()
            .map_err(|err| format!("the output device {name} reports no configuration: {err}"))?
            .collect();
        let candidates: Vec<Candidate> = ranges
            .iter()
            .filter_map(|range| {
                Some(Candidate {
                    channels: range.channels(),
                    min_rate: range.min_sample_rate(),
                    max_rate: range.max_sample_rate(),
                    format: format_of(range.sample_format())?,
                })
            })
            .collect();
        let choice = choose(&candidates, stream_rate).ok_or_else(|| {
            format!(
                "the output device {name} offers no sample format this build writes; \
                 the media window writes f32, f64, i16, i32, i8, u8 and u16"
            )
        })?;
        let rate = choice.rate;
        let config = cpal::StreamConfig {
            channels: choice.channels,
            sample_rate: rate,
            buffer_size: cpal::BufferSize::Default,
        };
        let shared = Arc::new(Shared::new(choice.channels));
        let error_shared = Arc::clone(&shared);
        let on_error = move |err: cpal::Error| {
            log::warn!("audio output stopped: {err}");
            error_shared.mark_lost(err.to_string());
        };
        let stream = build(&device, &config, &shared, choice.format, on_error)
            .map_err(|err| format!("the output device {name} cannot be opened: {err}"))?;
        stream
            .play()
            .map_err(|err| format!("the output stream cannot start: {err}"))?;
        Ok(Self {
            _stream: stream,
            shared,
            name,
            choice,
            device_id,
        })
    }
}

fn describe(device: &cpal::Device) -> String {
    device
        .description()
        .map(|description| description.name().to_string())
        .unwrap_or_else(|_| "output device".to_string())
}

fn format_of(format: cpal::SampleFormat) -> Option<Format> {
    match format {
        cpal::SampleFormat::F32 => Some(Format::F32),
        cpal::SampleFormat::F64 => Some(Format::F64),
        cpal::SampleFormat::I16 => Some(Format::I16),
        cpal::SampleFormat::I32 => Some(Format::I32),
        cpal::SampleFormat::I8 => Some(Format::I8),
        cpal::SampleFormat::U8 => Some(Format::U8),
        cpal::SampleFormat::U16 => Some(Format::U16),
        _ => None,
    }
}

fn build<E>(
    device: &cpal::Device,
    config: &cpal::StreamConfig,
    shared: &Arc<Shared>,
    format: Format,
    on_error: E,
) -> Result<cpal::Stream, cpal::Error>
where
    E: FnMut(cpal::Error) + Send + 'static,
{
    let mut on_error = on_error;
    macro_rules! stream {
        ($sample:ty) => {{
            let callback = Arc::clone(shared);
            device.build_output_stream(
                config.clone(),
                move |data: &mut [$sample], _| fill(data, &callback),
                move |err| on_error(err),
                None,
            )
        }};
    }
    match format {
        Format::F32 => stream!(f32),
        Format::F64 => stream!(f64),
        Format::I16 => stream!(i16),
        Format::I32 => stream!(i32),
        Format::I8 => stream!(i8),
        Format::U8 => stream!(u8),
        Format::U16 => stream!(u16),
    }
}

impl Sink for Output {
    fn rate(&self) -> u32 {
        self.choice.rate
    }

    fn channels(&self) -> u16 {
        self.choice.channels
    }

    fn name(&self) -> &str {
        &self.name
    }

    fn id(&self) -> &str {
        &self.device_id
    }

    fn push(&self, frames: &[f32]) -> usize {
        let channels = usize::from(self.choice.channels.max(1));
        let mut accepted = 0;
        for frame in frames.chunks(channels) {
            // Room is checked per frame so a partial frame is never queued.
            if self.shared.queue.capacity() - self.shared.queue.len() < channels {
                break;
            }
            for value in frame {
                if self.shared.queue.push(*value).is_err() {
                    return accepted;
                }
            }
            accepted += 1;
        }
        accepted
    }

    fn queued(&self) -> usize {
        self.shared.queued_frames()
    }

    fn capacity(&self) -> usize {
        QUEUE_FRAMES
    }

    fn played(&self) -> u64 {
        self.shared.frames_played.load(Ordering::Relaxed)
    }

    fn underruns(&self) -> u64 {
        self.shared.underruns.load(Ordering::Relaxed)
    }

    fn reset_played(&self) {
        self.shared.frames_played.store(0, Ordering::Relaxed);
    }

    fn set_playing(&self, playing: bool) {
        self.shared.playing.store(playing, Ordering::Relaxed);
    }

    fn set_volume(&self, volume: f32) {
        self.shared
            .volume
            .store(volume.clamp(0.0, 1.0).to_bits(), Ordering::Relaxed);
    }

    fn set_muted(&self, muted: bool) {
        self.shared.muted.store(muted, Ordering::Relaxed);
    }

    fn clear(&self) {
        while self.shared.queue.pop().is_some() {}
    }

    fn lost(&self) -> Option<String> {
        if !self.shared.lost.load(Ordering::Acquire) {
            return None;
        }
        self.shared
            .reason
            .lock()
            .unwrap_or_else(|err| err.into_inner())
            .clone()
            .or_else(|| Some("the output device stopped".to_string()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unit_samples_are_clipped_not_wrapped() {
        assert_eq!(f32::from_unit(2.0), 1.0);
        assert_eq!(f32::from_unit(-2.0), -1.0);
        assert_eq!(i16::from_unit(1.0), 32_767);
        assert_eq!(i16::from_unit(-1.0), -32_767);
        assert_eq!(i16::from_unit(0.0), 0);
        assert_eq!(i32::from_unit(1.0), i32::MAX);
        assert_eq!(i32::from_unit(-1.0), -2_147_483_647);
        assert_eq!(i8::from_unit(1.0), 127);
        assert_eq!(u8::from_unit(0.0), 128);
        assert_eq!(u8::from_unit(1.0), 255);
        assert_eq!(u8::from_unit(-1.0), 1);
        assert_eq!(u16::from_unit(0.0), 32_768);
        assert_eq!(u16::from_unit(-1.0), 1);
        assert_eq!(u16::from_unit(1.0), 65_535);
    }

    #[test]
    fn silence_is_written_while_paused() {
        let shared = Shared::new(2);
        shared.queue.push(0.5).unwrap();
        shared.queue.push(0.5).unwrap();
        let mut data = [1.0f32; 4];
        fill(&mut data, &shared);
        assert_eq!(data, [0.0; 4]);
        // Nothing was consumed, and nothing counts as played.
        assert_eq!(shared.queued_frames(), 1);
        assert_eq!(shared.frames_played.load(Ordering::Relaxed), 0);
    }

    #[test]
    fn playing_consumes_frames_and_counts_them() {
        let shared = Shared::new(2);
        shared.set_volume_for_test(1.0);
        shared.playing.store(true, Ordering::Relaxed);
        for value in [0.25, -0.25, 0.5, 0.5] {
            shared.queue.push(value).unwrap();
        }
        let mut data = [0.0f32; 4];
        fill(&mut data, &shared);
        assert_eq!(data, [0.25, -0.25, 0.5, 0.5]);
        assert_eq!(shared.frames_played.load(Ordering::Relaxed), 2);
        assert_eq!(shared.underruns.load(Ordering::Relaxed), 0);
    }

    #[test]
    fn volume_and_mute_scale_without_losing_the_count() {
        let shared = Shared::new(1);
        shared.playing.store(true, Ordering::Relaxed);
        shared.volume.store(0.5f32.to_bits(), Ordering::Relaxed);
        shared.queue.push(0.8).unwrap();
        let mut data = [0.0f32; 1];
        fill(&mut data, &shared);
        assert!((data[0] - 0.4).abs() < 1e-6);
        assert_eq!(shared.frames_played.load(Ordering::Relaxed), 1);

        shared.muted.store(true, Ordering::Relaxed);
        shared.queue.push(0.8).unwrap();
        fill(&mut data, &shared);
        assert_eq!(data[0], 0.0);
        // Muting is a user choice, not a gap: the clock still advances.
        assert_eq!(shared.frames_played.load(Ordering::Relaxed), 2);
    }

    #[test]
    fn an_empty_queue_fills_silence_and_counts_an_underrun_without_advancing() {
        let shared = Shared::new(2);
        shared.playing.store(true, Ordering::Relaxed);
        let mut data = [0.7f32; 6];
        fill(&mut data, &shared);
        assert_eq!(data, [0.0; 6]);
        assert_eq!(shared.underruns.load(Ordering::Relaxed), 3);
        assert_eq!(shared.frames_played.load(Ordering::Relaxed), 0);
    }

    #[test]
    fn a_queue_that_runs_dry_keeps_the_channels_aligned() {
        let shared = Shared::new(2);
        shared.playing.store(true, Ordering::Relaxed);
        // One frame only, so the second frame cannot be taken whole.
        shared.queue.push(0.1).unwrap();
        shared.queue.push(0.2).unwrap();
        let mut data = [0.0f32; 4];
        fill(&mut data, &shared);
        assert_eq!(data, [0.1, 0.2, 0.0, 0.0]);
        assert_eq!(shared.frames_played.load(Ordering::Relaxed), 1);
        assert_eq!(shared.underruns.load(Ordering::Relaxed), 1);
    }

    impl Shared {
        fn set_volume_for_test(&self, volume: f32) {
            self.volume.store(volume.to_bits(), Ordering::Relaxed);
        }
    }
}
