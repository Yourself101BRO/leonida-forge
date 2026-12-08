//! The audio producer of the video window, on its own thread and device.
//!
//! The video worker and this producer share only the read-only payload: each
//! opens its own container index, cursors and decoder over a duplicated file
//! handle, and every read is positional. Nothing in the video path waits for
//! an audio decode, so a slow or stalled picture cannot starve the sound.
//!
//! Transport is coordinated with generation ids. A seek, a track change and a
//! stop carry one, and the producer answers with the sample frame it actually
//! resumes at and the device frame count at that instant. The picture anchors
//! its clock on that acknowledgement, so sound and time cannot disagree, and a
//! late answer for an older generation is ignored rather than applied.
//!
//! Counters keep three things apart: samples the decoder produced, samples the
//! device queue accepted, and samples the device consumed. A device that runs
//! dry is counted by the device itself; a silence this producer inserted is
//! never counted as audio.

use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicUsize, Ordering};
use std::sync::mpsc::{Receiver, Sender, SyncSender, TryRecvError};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use lforge_bink2::AudioFrame;
use lforge_media::Resampler;
use lforge_media::bink::{AudioBlock, AudioProducer, Info, Payload};
use lforge_rage9::kb2::Limits;

use crate::audio::{Output, Sink, mapping};

/// How often the producer looks at its queue and commands.
const TICK: Duration = Duration::from_millis(5);
/// Sound queued ahead of the device so ordinary jitter never reaches silence.
/// It is well below the device's 0.5 s capacity, so a burst of decoding (or a
/// stalled picture) has room to fill more.
const LEAD_MS: u64 = 250;
/// Longest transport command the producer may take to acknowledge.
const ACK_TIMEOUT: Duration = Duration::from_millis(500);
/// How long a lost device is left alone before it is opened again.
const REOPEN_INTERVAL: Duration = Duration::from_secs(2);

/// A device loss an acceptance run can ask for, in milliseconds.
///
/// A physical unplug is not scriptable, so this forces the same path the
/// device error handler takes: the stream is dropped, reopened, and the
/// producer resumes at the media position the device had consumed. Unset,
/// which is the default, costs one variable lookup.
fn simulated_loss() -> Option<Duration> {
    std::env::var("LFORGE_BK2_DEVICE_LOSS_MS")
        .ok()
        .and_then(|value| value.parse::<u64>().ok())
        .filter(|millis| *millis > 0)
        .map(Duration::from_millis)
}

/// A sample position an acknowledgement or command carries.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Ack {
    /// Generation this answer belongs to.
    pub generation: u64,
    /// Sample frame of the selected track where output resumes.
    pub sample: u64,
    /// Device frames consumed when output resumed. The picture's clock starts
    /// from here, so samples the device played between the answer and the
    /// picture reading it are counted exactly once.
    pub played: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Transport {
    Playing,
    Paused,
}

#[derive(Debug)]
enum Command {
    Play {
        generation: u64,
    },
    Pause {
        generation: u64,
    },
    Seek {
        generation: u64,
        sample: u64,
        transport: Transport,
    },
    Track {
        generation: u64,
        track: usize,
        sample: u64,
        transport: Transport,
    },
    Volume(f32),
    Mute(bool),
}

/// What the producer produced and what the device did with it.
#[derive(Default, Clone, Copy, Debug)]
pub struct AudioTotals {
    /// Records the decoder returned samples for.
    pub records: u64,
    /// Sample frames the decoder produced.
    pub decoded: u64,
    /// Sample frames the device queue accepted.
    pub pushed: u64,
    /// Sample frames thrown away by an intentional seek or track change.
    pub discarded: u64,
    /// Sample frames lost with a failed device, which the caller did not ask
    /// for.
    pub lost: u64,
    /// Times an involuntary device loss repositioned the producer.
    pub repositions: u64,
    /// Frames the device filled with silence because its queue ran dry.
    pub underruns: u64,
    /// Frames of the final device buffer padded with silence after the track's
    /// own end. Only callbacks after the source reported its end are counted
    /// here; silence after a decode or channel-mapping error is starvation, and
    /// that run reports the error that caused it.
    pub end_underruns: u64,
    /// Decode or read errors.
    pub errors: u64,
    /// Sample frames the container declares for the selected track.
    pub declared: u64,
    pub source_rate: u32,
    pub device_rate: u32,
    /// Device frames waiting to play.
    pub queued: usize,
    /// Device frames consumed since the movie opened.
    pub played: u64,
    /// Device reopens.
    pub reopens: u64,
}

/// State published by the producer for the picture and the window.
#[derive(Default)]
struct Status {
    rate: AtomicU32,
    queued: AtomicUsize,
    played: AtomicU64,
    underruns: AtomicU64,
    generation: AtomicU64,
    exhausted: AtomicBool,
    ended: AtomicBool,
    device: Mutex<String>,
    totals: Mutex<AudioTotals>,
}

impl Status {
    fn publish(&self, pump: &Pump, ended: bool) {
        self.rate.store(pump.device_rate(), Ordering::Relaxed);
        self.queued.store(pump.sink.queued(), Ordering::Relaxed);
        self.played.store(pump.played(), Ordering::Relaxed);
        self.underruns.store(pump.underruns(), Ordering::Relaxed);
        self.generation.store(pump.generation, Ordering::Relaxed);
        self.exhausted.store(pump.exhausted, Ordering::Relaxed);
        self.ended.store(ended, Ordering::Relaxed);
        let mut totals = self.totals.lock().unwrap_or_else(|err| err.into_inner());
        *totals = pump.totals();
    }

    fn set_device(&self, name: &str) {
        let mut slot = self.device.lock().unwrap_or_else(|err| err.into_inner());
        if *slot != name {
            *slot = name.to_string();
        }
    }
}

/// The decoding and device pump, kept apart from the thread so a fake sink and
/// a fake record source can drive the same logic in tests.
struct Pump {
    sink: Box<dyn Sink>,
    source: Box<dyn Blocks>,
    track: usize,
    resampler: Resampler,
    /// Device-channel frames waiting for room in the queue.
    pending: Vec<f32>,
    scratch: AudioFrame,
    /// Whether the device stream has been started. It starts only once sound
    /// is queued, so its first callback is not silence.
    started: bool,
    /// Device underruns recorded when the producer reached the end.
    underruns_at_end: Option<u64>,
    /// Sample rate of the selected track.
    source_rate: u32,
    /// Channels of the selected track.
    source_channels: u16,
    playing: bool,
    exhausted: bool,
    /// Whether `exhausted` came from the source reporting its own end rather
    /// than from an error that cut the track short. Only the first is followed
    /// by unavoidable silence.
    eof: bool,
    /// Device frames consumed before the current device was opened.
    played_base: u64,
    /// Source sample the device count `origin_device` belongs to. Together
    /// they map a device count back to the media position after any seek.
    origin_source: u64,
    origin_device: u64,
    /// Underruns before the current device was opened.
    underrun_base: u64,
    reopens: u64,
    generation: u64,
    records: u64,
    decoded: u64,
    pushed: u64,
    discarded: u64,
    lost_samples: u64,
    repositions: u64,
    errors: u64,
    declared: u64,
}

/// A source of decoded blocks, so the pump is not tied to a real payload.
trait Blocks {
    fn is_available(&self, track: usize) -> bool;
    fn declared_total(&mut self, track: usize) -> Result<u64, String>;
    fn seek(&mut self, track: usize, sample: u64) -> Result<u64, String>;
    fn pull(&mut self, track: usize, out: &mut AudioFrame) -> Result<Option<AudioBlock>, String>;
}

impl Blocks for AudioProducer {
    fn is_available(&self, track: usize) -> bool {
        AudioProducer::is_available(self, track)
    }

    fn declared_total(&mut self, track: usize) -> Result<u64, String> {
        AudioProducer::declared_total(self, track).map_err(|err| err.to_string())
    }

    fn seek(&mut self, track: usize, sample: u64) -> Result<u64, String> {
        AudioProducer::seek(self, track, sample).map_err(|err| err.to_string())
    }

    fn pull(&mut self, track: usize, out: &mut AudioFrame) -> Result<Option<AudioBlock>, String> {
        AudioProducer::pull(self, track, out).map_err(|err| err.to_string())
    }
}

impl Pump {
    fn new(sink: Box<dyn Sink>, source: Box<dyn Blocks>, track: usize) -> Self {
        let rate = sink.rate();
        Self {
            sink,
            source,
            track,
            resampler: Resampler::new(1, rate, 1),
            pending: Vec::new(),
            scratch: AudioFrame::default(),
            started: false,
            underruns_at_end: None,
            source_rate: 1,
            source_channels: 1,
            playing: false,
            exhausted: false,
            eof: false,
            played_base: 0,
            origin_source: 0,
            origin_device: 0,
            underrun_base: 0,
            reopens: 0,
            generation: 0,
            records: 0,
            decoded: 0,
            pushed: 0,
            discarded: 0,
            lost_samples: 0,
            repositions: 0,
            errors: 0,
            declared: 0,
        }
    }

    fn device_rate(&self) -> u32 {
        self.sink.rate()
    }

    fn played(&self) -> u64 {
        self.played_base.saturating_add(self.sink.played())
    }

    fn underruns(&self) -> u64 {
        self.underrun_base.saturating_add(self.sink.underruns())
    }

    /// The source sample a device frame count corresponds to, following the
    /// last seek and the rate conversion.
    fn media_sample(&self, played: u64) -> u64 {
        let delta = played.saturating_sub(self.origin_device) as f64;
        let scaled =
            delta * f64::from(self.source_rate.max(1)) / f64::from(self.sink.rate().max(1));
        self.origin_source
            .saturating_add(scaled.round().max(0.0) as u64)
    }

    fn totals(&self) -> AudioTotals {
        AudioTotals {
            records: self.records,
            decoded: self.decoded,
            pushed: self.pushed,
            discarded: self.discarded,
            lost: self.lost_samples,
            repositions: self.repositions,
            underruns: self.underruns(),
            end_underruns: self
                .underruns_at_end
                .map_or(0, |at| self.underruns().saturating_sub(at)),
            errors: self.errors,
            declared: self.declared,
            source_rate: self.source_rate,
            device_rate: self.sink.rate(),
            queued: self.sink.queued(),
            played: self.played(),
            reopens: self.reopens,
        }
    }

    /// Rebuilds the resampler for the selected track at the device rate.
    fn retune(&mut self, source_rate: u32, channels: u16) {
        self.source_rate = source_rate.max(1);
        self.source_channels = channels.max(1);
        self.resampler = Resampler::new(self.source_rate, self.sink.rate(), self.source_channels);
        self.pending.clear();
    }

    /// Positions the producer at an exact source sample and reports where it
    /// actually resumed. Samples queued for the old position are discarded and
    /// counted: this is an intentional command, not a loss.
    fn position(&mut self, track: usize, sample: u64, generation: u64) -> Ack {
        let discarded = self.sink.queued() as u64;
        self.discarded = self.discarded.saturating_add(discarded);
        self.sink.clear();
        self.pending.clear();
        self.resampler.reset();
        self.sink.set_playing(false);
        self.started = false;
        self.underruns_at_end = None;
        self.generation = generation;
        self.exhausted = false;
        self.eof = false;
        match self.source.seek(track, sample) {
            Ok(actual) => {
                let at = self.played();
                self.origin_source = actual;
                self.origin_device = at;
                Ack {
                    generation,
                    sample: actual,
                    played: at,
                }
            }
            Err(reason) => {
                log::warn!("audio seek failed: {reason}");
                self.errors = self.errors.saturating_add(1);
                let at = self.played();
                self.origin_source = sample;
                self.origin_device = at;
                Ack {
                    generation,
                    sample,
                    played: at,
                }
            }
        }
    }

    /// Ends the run. Whatever the device still holds is thrown away by the
    /// close, which is an intentional command like a seek, so those frames are
    /// counted as discarded rather than left as an unexplained difference.
    fn stop(&mut self) {
        let queued = self.sink.queued() as u64;
        self.discarded = self.discarded.saturating_add(queued);
        self.sink.clear();
        self.pending.clear();
        self.playing = false;
        self.started = false;
        self.sink.set_playing(false);
    }

    /// Queues sound until the device holds the lead, or the track ends.
    fn fill(&mut self) {
        let lead = (u64::from(self.device_rate()) * LEAD_MS / 1000) as usize;
        let channels = self.sink.channels().max(1);
        let mut guard = 0u32;
        while self.playing && !self.exhausted && guard < 64 {
            guard += 1;
            if !self.pending.is_empty() {
                let accepted = self.sink.push(&self.pending);
                let consumed = accepted.saturating_mul(usize::from(channels));
                let consumed = consumed.min(self.pending.len());
                self.pending.drain(..consumed);
                self.pushed = self.pushed.saturating_add(accepted as u64);
                if !self.pending.is_empty() {
                    break;
                }
            }
            if self.sink.queued() >= lead {
                break;
            }
            match self.source.pull(self.track, &mut self.scratch) {
                Ok(Some(block)) => {
                    self.records = self.records.saturating_add(1);
                    self.decoded = self.decoded.saturating_add(block.samples as u64);
                    let mut resampled = Vec::new();
                    self.resampler.process(&self.scratch.data, &mut resampled);
                    let mut mapped = Vec::new();
                    if let Err(reason) =
                        mapping::map(&resampled, self.source_channels, channels, &mut mapped)
                    {
                        log::warn!("audio channel mapping failed: {reason}");
                        self.errors = self.errors.saturating_add(1);
                        self.exhausted = true;
                        break;
                    }
                    self.pending = mapped;
                }
                Ok(None) => {
                    self.exhausted = true;
                    self.eof = true;
                    break;
                }
                Err(reason) => {
                    log::warn!("audio decode failed: {reason}");
                    self.errors = self.errors.saturating_add(1);
                    self.exhausted = true;
                    break;
                }
            }
        }
        if self.exhausted && self.eof && self.underruns_at_end.is_none() {
            self.underruns_at_end = Some(self.underruns());
        }
        // The stream starts only with sound behind it. Starting it on an empty
        // queue would make the device render a silent callback and count it as
        // starvation before the producer had a chance to run.
        if self.playing && !self.started && self.sink.queued() > 0 {
            self.sink.set_playing(true);
            self.started = true;
        }
    }

    /// Drops what the device holds when it is replaced. The samples were never
    /// heard; they are counted as a reposition, not as an underrun.
    fn lost(&mut self, reason: &str, played: u64, underruns: u64) {
        log::warn!("audio device lost: {reason}");
        self.played_base = played;
        self.underrun_base = underruns;
        self.reopens = self.reopens.saturating_add(1);
        self.pending.clear();
        self.started = false;
        self.underruns_at_end = None;
        // Every accepted frame that has neither played nor been discarded is
        // lost with the device. Counting it from the totals leaves nothing
        // unaccounted even when the callback is between its two reads.
        let lost_now = self
            .pushed
            .saturating_sub(played)
            .saturating_sub(self.discarded)
            .saturating_sub(self.lost_samples);
        self.lost_samples = self.lost_samples.saturating_add(lost_now);
        // Resume at the media position the device actually consumed, so heard
        // sound is neither repeated nor skipped. The position follows the last
        // seek and the rate conversion, not a count since the movie opened.
        let sample = self.media_sample(played);
        let generation = self.generation.wrapping_add(1);
        self.generation = generation;
        if self.source.seek(self.track, sample).is_err() {
            self.errors = self.errors.saturating_add(1);
        }
        self.origin_source = sample;
        self.origin_device = played;
        self.resampler.reset();
        self.exhausted = false;
        self.eof = false;
        self.repositions = self.repositions.saturating_add(1);
    }
}

/// The audio thread's public handle.
pub struct AudioWorker {
    commands: Option<Sender<Command>>,
    acks: Option<Receiver<Ack>>,
    status: Arc<Status>,
    cancel: Arc<AtomicBool>,
    thread: Option<std::thread::JoinHandle<()>>,
    available: bool,
}

impl AudioWorker {
    /// Opens the device and the producer on a new thread.
    ///
    /// Blocks until the device and the container are ready, so the picture can
    /// decide its clock policy before it starts. A failure is reported as an
    /// unavailable worker rather than an error: a movie still plays silently.
    pub fn spawn(payload: Payload, info: &Info, track: usize, volume: f32, muted: bool) -> Self {
        let (outgoing, incoming) = std::sync::mpsc::channel();
        let (acks_out, acks_in) = std::sync::mpsc::channel();
        let (ready_out, ready_in) = std::sync::mpsc::sync_channel(1);
        let status = Arc::new(Status::default());
        let cancel = Arc::new(AtomicBool::new(false));
        let thread = {
            let status = Arc::clone(&status);
            let cancel = Arc::clone(&cancel);
            let info = info.clone();
            std::thread::Builder::new()
                .name("media-audio".into())
                .spawn(move || {
                    run(
                        payload, info, track, volume, muted, incoming, acks_out, status, cancel,
                        ready_out,
                    );
                })
                .ok()
        };
        let available = match (&thread, ready_in.recv_timeout(Duration::from_secs(5))) {
            (Some(_), Ok(Ok(()))) => true,
            (Some(_), Ok(Err(reason))) => {
                log::warn!("audio is unavailable: {reason}");
                false
            }
            _ => false,
        };
        Self {
            commands: Some(outgoing),
            acks: Some(acks_in),
            status,
            cancel,
            thread,
            available,
        }
    }

    /// Whether a device and a decodable track are live.
    pub fn available(&self) -> bool {
        self.available
    }

    /// Device sample rate in Hz, or zero when no device is open.
    pub fn rate(&self) -> u32 {
        self.status.rate.load(Ordering::Relaxed)
    }

    /// Device frames waiting to play.
    pub fn queued(&self) -> usize {
        self.status.queued.load(Ordering::Relaxed)
    }

    /// Device frames consumed since the movie opened.
    pub fn played(&self) -> u64 {
        self.status.played.load(Ordering::Relaxed)
    }

    pub fn device(&self) -> String {
        self.status
            .device
            .lock()
            .unwrap_or_else(|err| err.into_inner())
            .clone()
    }

    pub fn totals(&self) -> AudioTotals {
        *self
            .status
            .totals
            .lock()
            .unwrap_or_else(|err| err.into_inner())
    }

    pub fn ended(&self) -> bool {
        self.status.ended.load(Ordering::Relaxed)
    }

    fn send(&self, command: Command) {
        if let Some(commands) = &self.commands {
            let _ = commands.send(command);
        }
    }

    pub fn play(&self, generation: u64) {
        self.send(Command::Play { generation });
    }

    pub fn pause(&self, generation: u64) {
        self.send(Command::Pause { generation });
    }

    pub fn volume(&self, volume: f32) {
        self.send(Command::Volume(volume));
    }

    pub fn mute(&self, muted: bool) {
        self.send(Command::Mute(muted));
    }

    /// Positions the sound and waits for the answer, so the picture's clock can
    /// anchor on the exact sample the producer resumed at.
    pub fn seek(&self, generation: u64, sample: u64, transport: Transport) -> Option<Ack> {
        self.send(Command::Seek {
            generation,
            sample,
            transport,
        });
        self.await_ack(generation)
    }

    pub fn select(
        &self,
        generation: u64,
        track: usize,
        sample: u64,
        transport: Transport,
    ) -> Option<Ack> {
        self.send(Command::Track {
            generation,
            track,
            sample,
            transport,
        });
        self.await_ack(generation)
    }

    fn await_ack(&self, generation: u64) -> Option<Ack> {
        let acks = self.acks.as_ref()?;
        let deadline = Instant::now() + ACK_TIMEOUT;
        loop {
            let left = deadline.saturating_duration_since(Instant::now());
            match acks.recv_timeout(left) {
                Ok(ack) if ack.generation == generation => return Some(ack),
                // An answer for an older command was still in flight.
                Ok(_) => continue,
                Err(_) => return None,
            }
        }
    }
}

impl Drop for AudioWorker {
    fn drop(&mut self) {
        self.cancel.store(true, Ordering::Relaxed);
        // Closing the command channel also wakes the thread.
        self.commands = None;
        self.acks = None;
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

/// The audio thread.
#[allow(clippy::too_many_arguments)]
fn run(
    payload: Payload,
    info: Info,
    track: usize,
    volume: f32,
    muted: bool,
    commands: Receiver<Command>,
    acks: Sender<Ack>,
    status: Arc<Status>,
    cancel: Arc<AtomicBool>,
    ready: SyncSender<Result<(), String>>,
) {
    if info.tracks.is_empty() {
        let _ = ready.send(Err("the movie carries no audio track".to_string()));
        return;
    }
    let producer = match AudioProducer::from_payload(payload, &Limits::addressable()) {
        Ok(producer) => producer,
        Err(reason) => {
            let _ = ready.send(Err(reason.to_string()));
            return;
        }
    };
    if !producer.is_available(track) {
        let _ = ready.send(Err("the audio track has no decoder".to_string()));
        return;
    }
    let Ok(sink) = Output::open(u32::from(info.tracks[track].rate)) else {
        let _ = ready.send(Err("no audio output device is available".to_string()));
        return;
    };
    sink.set_volume(volume);
    sink.set_muted(muted);
    status.set_device(sink.name());
    let name = sink.name().to_string();

    let mut pump = Pump::new(Box::new(sink), Box::new(producer), track);
    pump.retune(
        u32::from(info.tracks[track].rate),
        info.tracks[track].channels,
    );
    pump.declared = pump.source.declared_total(track).unwrap_or(0);
    status.publish(&pump, false);
    let _ = ready.send(Ok(()));
    log::debug!(
        "audio produced on its own thread: device={name} rate={} track={} declared={}",
        pump.device_rate(),
        track,
        pump.declared
    );

    let mut reopen_at = Instant::now();
    let mut volume = volume;
    let mut muted = muted;
    // Only ever set by an acceptance run; see `simulated_loss`.
    let loss_at = simulated_loss().map(|after| Instant::now() + after);
    let mut forced_loss = false;
    loop {
        if cancel.load(Ordering::Relaxed) {
            break;
        }
        let mut closed = false;
        loop {
            match commands.try_recv() {
                Ok(Command::Play { generation }) => {
                    pump.generation = generation;
                    pump.playing = true;
                }
                Ok(Command::Pause { generation }) => {
                    pump.generation = generation;
                    pump.playing = false;
                    pump.started = false;
                    pump.sink.set_playing(false);
                }
                Ok(Command::Seek {
                    generation,
                    sample,
                    transport,
                }) => {
                    let ack = pump.position(track, sample, generation);
                    pump.playing = transport == Transport::Playing;
                    let _ = acks.send(ack);
                }
                Ok(Command::Track {
                    generation,
                    track: selected,
                    sample,
                    transport,
                }) => {
                    if selected < info.tracks.len() && pump.source.is_available(selected) {
                        pump.track = selected;
                        pump.retune(
                            u32::from(info.tracks[selected].rate),
                            info.tracks[selected].channels,
                        );
                        pump.exhausted = false;
                        pump.declared = pump.source.declared_total(selected).unwrap_or(0);
                    }
                    let ack = pump.position(pump.track, sample, generation);
                    pump.playing = transport == Transport::Playing;
                    let _ = acks.send(ack);
                }
                Ok(Command::Volume(value)) => {
                    volume = value;
                    pump.sink.set_volume(value);
                }
                Ok(Command::Mute(value)) => {
                    muted = value;
                    pump.sink.set_muted(value);
                }
                Err(TryRecvError::Empty) => break,
                Err(TryRecvError::Disconnected) => {
                    closed = true;
                    break;
                }
            }
        }
        if closed {
            break;
        }

        let forced = !forced_loss && loss_at.is_some_and(|at| Instant::now() >= at);
        if forced {
            forced_loss = true;
        }
        let lost = forced
            .then(|| "a loss injected for acceptance".to_string())
            .or_else(|| pump.sink.lost());
        if let Some(reason) = lost
            && Instant::now() >= reopen_at
        {
            let played = pump.played();
            let underruns = pump.underruns();
            reopen_at = Instant::now() + REOPEN_INTERVAL;
            match Output::open(u32::from(info.tracks[pump.track].rate)) {
                Ok(replacement) => {
                    replacement.set_volume(volume);
                    replacement.set_muted(muted);
                    pump.lost(&reason, played, underruns);
                    pump.sink = Box::new(replacement);
                    // The new device may consume a different rate, so the
                    // conversion is rebuilt for it rather than reused.
                    pump.retune(pump.source_rate, pump.source_channels);
                    status.set_device(pump.sink.name());
                }
                Err(reason) => log::warn!("audio device could not be reopened: {reason}"),
            }
        }

        pump.fill();
        // Once nothing is left to produce and the queue has drained, the
        // stream is stopped instead of asking the device to render silence
        // forever, which would inflate its underrun count after the movie.
        if pump.exhausted && pump.sink.queued() == 0 && pump.playing {
            pump.playing = false;
            pump.started = false;
            pump.sink.set_playing(false);
        }
        // The stream is fully played when no record is left and the queue has
        // drained. The timeline may be longer than the picture's, which the
        // picture reports rather than truncating.
        let ended = pump.exhausted && pump.sink.queued() == 0;
        status.publish(&pump, ended);
        std::thread::sleep(TICK);
    }
    pump.stop();
    status.publish(&pump, pump.exhausted && pump.sink.queued() == 0);
    log::debug!(
        "audio producer stopped: records={} decoded={} pushed={} discarded={} repositions={} underruns={}",
        pump.records,
        pump.decoded,
        pump.pushed,
        pump.discarded,
        pump.repositions,
        pump.underruns()
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, AtomicUsize};

    /// A sink whose queue and play position the test moves by hand.
    struct FakeSink {
        played: AtomicU64,
        underruns: AtomicU64,
        queued: AtomicUsize,
        playing: AtomicBool,
        capacity: usize,
    }

    impl FakeSink {
        fn new(capacity: usize) -> Self {
            Self {
                played: AtomicU64::new(0),
                underruns: AtomicU64::new(0),
                queued: AtomicUsize::new(0),
                playing: AtomicBool::new(false),
                capacity,
            }
        }

        /// Consumes `frames` of queued audio, as the device callback would.
        fn play(&self, frames: u64) {
            let queued = u64::try_from(self.queued()).unwrap_or(0);
            let taken = frames.min(queued);
            self.played.fetch_add(taken, Ordering::Relaxed);
            self.queued.store(
                usize::try_from(queued - taken).unwrap_or(0),
                Ordering::Relaxed,
            );
        }

        /// Queues frames without consuming any, as a producer would.
        fn fill(&self, frames: usize) {
            self.queued.fetch_add(frames, Ordering::Relaxed);
        }

        /// Records device callbacks that found nothing to play.
        fn starve(&self, callbacks: u64) {
            self.underruns.fetch_add(callbacks, Ordering::Relaxed);
        }
    }

    impl Sink for FakeSink {
        fn rate(&self) -> u32 {
            48_000
        }
        fn channels(&self) -> u16 {
            2
        }
        fn name(&self) -> &str {
            "fake"
        }
        fn id(&self) -> &str {
            "fake"
        }
        fn push(&self, frames: &[f32]) -> usize {
            let wanted = frames.len() / 2;
            let room = self.capacity.saturating_sub(self.queued());
            let accepted = wanted.min(room);
            self.queued.fetch_add(accepted, Ordering::Relaxed);
            accepted
        }
        fn queued(&self) -> usize {
            self.queued.load(Ordering::Relaxed)
        }
        fn capacity(&self) -> usize {
            self.capacity
        }
        fn played(&self) -> u64 {
            self.played.load(Ordering::Relaxed)
        }
        fn underruns(&self) -> u64 {
            self.underruns.load(Ordering::Relaxed)
        }
        fn reset_played(&self) {
            self.played.store(0, Ordering::Relaxed);
        }
        fn set_playing(&self, playing: bool) {
            self.playing.store(playing, Ordering::Relaxed);
        }
        fn set_volume(&self, _: f32) {}
        fn set_muted(&self, _: bool) {}
        fn clear(&self) {
            self.queued.store(0, Ordering::Relaxed);
        }
        fn lost(&self) -> Option<String> {
            None
        }
    }

    /// A source that emits fixed-size silent blocks from a known timeline.
    struct FakeBlocks {
        total: u64,
        per_block: usize,
        position: u64,
        exhausted: bool,
    }

    impl FakeBlocks {
        fn new(total: u64, per_block: usize) -> Self {
            Self {
                total,
                per_block,
                position: 0,
                exhausted: false,
            }
        }
    }

    impl Blocks for FakeBlocks {
        fn is_available(&self, _: usize) -> bool {
            true
        }
        fn declared_total(&mut self, _: usize) -> Result<u64, String> {
            Ok(self.total)
        }
        fn seek(&mut self, _: usize, sample: u64) -> Result<u64, String> {
            self.position = sample.min(self.total);
            self.exhausted = false;
            Ok(self.position)
        }
        fn pull(&mut self, _: usize, out: &mut AudioFrame) -> Result<Option<AudioBlock>, String> {
            out.data.clear();
            out.samples = 0;
            if self.exhausted || self.position >= self.total {
                self.exhausted = true;
                return Ok(None);
            }
            let samples = self
                .per_block
                .min(usize::try_from(self.total - self.position).unwrap_or(usize::MAX));
            let block = AudioBlock {
                frame: 0,
                sample: self.position,
                samples,
                trimmed: 0,
            };
            self.position += samples as u64;
            out.samples = samples;
            out.channels = 1;
            out.data.resize(samples, 0.0);
            Ok(Some(block))
        }
    }

    /// A source that reports the end of the track with an error, not a stop.
    struct FailingBlocks {
        left: u64,
    }

    impl Blocks for FailingBlocks {
        fn is_available(&self, _: usize) -> bool {
            true
        }
        fn declared_total(&mut self, _: usize) -> Result<u64, String> {
            Ok(0)
        }
        fn seek(&mut self, _: usize, sample: u64) -> Result<u64, String> {
            Ok(sample)
        }
        fn pull(&mut self, _: usize, out: &mut AudioFrame) -> Result<Option<AudioBlock>, String> {
            out.data.clear();
            out.samples = 0;
            if self.left == 0 {
                return Err("injected decode failure".to_string());
            }
            self.left -= 1;
            out.samples = 1_920;
            out.channels = 1;
            out.data.resize(1_920, 0.0);
            Ok(Some(AudioBlock {
                frame: 0,
                sample: 0,
                samples: 1_920,
                trimmed: 0,
            }))
        }
    }

    /// A pump with a fake sink and a fake record source, at a matching rate.
    fn pump(total: u64, per_block: usize, capacity: usize) -> (Pump, Arc<FakeSink>) {
        let sink = Arc::new(FakeSink::new(capacity));
        struct Shared(Arc<FakeSink>);
        impl Sink for Shared {
            fn rate(&self) -> u32 {
                self.0.rate()
            }
            fn channels(&self) -> u16 {
                self.0.channels()
            }
            fn name(&self) -> &str {
                self.0.name()
            }
            fn id(&self) -> &str {
                self.0.id()
            }
            fn push(&self, frames: &[f32]) -> usize {
                self.0.push(frames)
            }
            fn queued(&self) -> usize {
                self.0.queued()
            }
            fn capacity(&self) -> usize {
                self.0.capacity()
            }
            fn played(&self) -> u64 {
                self.0.played()
            }
            fn underruns(&self) -> u64 {
                self.0.underruns()
            }
            fn reset_played(&self) {
                self.0.reset_played()
            }
            fn set_playing(&self, playing: bool) {
                self.0.set_playing(playing)
            }
            fn set_volume(&self, volume: f32) {
                self.0.set_volume(volume)
            }
            fn set_muted(&self, muted: bool) {
                self.0.set_muted(muted)
            }
            fn clear(&self) {
                self.0.clear()
            }
            fn lost(&self) -> Option<String> {
                self.0.lost()
            }
        }
        let pump = Pump::new(
            Box::new(Shared(Arc::clone(&sink))),
            Box::new(FakeBlocks::new(total, per_block)),
            0,
        );
        (pump, sink)
    }

    #[test]
    fn only_the_sources_own_end_makes_trailing_silence_a_tail() {
        // A track that ends by itself: the first fill sees the end, and the
        // queue is still full, so nothing has underrun yet.
        let (mut pump, sink) = pump(3_000, 1_920, 24_000);
        pump.retune(48_000, 1);
        pump.playing = true;
        pump.fill();
        assert!(pump.eof);
        assert_eq!(pump.underruns_at_end, Some(0));
        // Draining the queue and letting the device starve is the tail.
        sink.play(sink.queued() as u64);
        sink.starve(120);
        let totals = pump.totals();
        assert_eq!(totals.underruns, 120);
        assert_eq!(totals.end_underruns, 120);
    }

    #[test]
    fn a_track_cut_short_by_an_error_reports_starvation_not_a_tail() {
        let sink = Arc::new(FakeSink::new(24_000));
        struct Shared(Arc<FakeSink>);
        impl Sink for Shared {
            fn rate(&self) -> u32 {
                self.0.rate()
            }
            fn channels(&self) -> u16 {
                self.0.channels()
            }
            fn name(&self) -> &str {
                self.0.name()
            }
            fn id(&self) -> &str {
                self.0.id()
            }
            fn push(&self, frames: &[f32]) -> usize {
                self.0.push(frames)
            }
            fn queued(&self) -> usize {
                self.0.queued()
            }
            fn capacity(&self) -> usize {
                self.0.capacity()
            }
            fn played(&self) -> u64 {
                self.0.played()
            }
            fn underruns(&self) -> u64 {
                self.0.underruns()
            }
            fn reset_played(&self) {
                self.0.reset_played()
            }
            fn set_playing(&self, playing: bool) {
                self.0.set_playing(playing)
            }
            fn set_volume(&self, volume: f32) {
                self.0.set_volume(volume)
            }
            fn set_muted(&self, muted: bool) {
                self.0.set_muted(muted)
            }
            fn clear(&self) {
                self.0.clear()
            }
            fn lost(&self) -> Option<String> {
                self.0.lost()
            }
        }
        // The source fails after one record, so the track is cut short.
        let mut pump = Pump::new(
            Box::new(Shared(Arc::clone(&sink))),
            Box::new(FailingBlocks { left: 1 }),
            0,
        );
        pump.retune(48_000, 1);
        pump.playing = true;
        pump.fill();
        assert!(pump.exhausted);
        assert!(!pump.eof, "an error is not the source's own end");
        assert_eq!(pump.errors, 1);
        sink.play(sink.queued() as u64);
        sink.starve(80);
        let totals = pump.totals();
        assert_eq!(totals.underruns, 80);
        assert_eq!(
            totals.end_underruns, 0,
            "silence after a truncated track is starvation"
        );
    }

    #[test]
    fn a_closed_run_counts_the_queued_samples_as_discarded() {
        let (mut pump, sink) = pump(1_000_000, 1_920, 24_000);
        pump.retune(48_000, 1);
        pump.playing = true;
        pump.fill();
        let queued = sink.queued() as u64;
        assert!(queued > 0);
        pump.stop();
        assert_eq!(sink.queued(), 0);
        assert_eq!(pump.discarded, queued);
        assert_eq!(pump.lost_samples, 0);
        let totals = pump.totals();
        assert_eq!(
            totals.pushed,
            totals.played + totals.discarded + totals.lost
        );
    }

    #[test]
    fn a_positioned_ack_reports_the_sample_and_the_device_count() {
        let (mut pump, sink) = pump(10_000, 1_920, 24_000);
        pump.retune(48_000, 1);
        let ack = pump.position(0, 7_000, 9);
        assert_eq!(ack.generation, 9);
        assert_eq!(ack.sample, 7_000);
        assert_eq!(ack.played, 0);
        // The device consumes from its queue; the count is cumulative.
        sink.fill(500);
        sink.play(500);
        assert_eq!(pump.played(), 500);
    }

    #[test]
    fn a_seek_discards_only_queued_samples_and_counts_them() {
        let (mut pump, sink) = pump(100_000, 1_920, 24_000);
        pump.retune(48_000, 1);
        pump.playing = true;
        pump.fill();
        let queued = sink.queued() as u64;
        assert!(queued > 0);
        let ack = pump.position(0, 1_000, 2);
        assert_eq!(ack.sample, 1_000);
        assert_eq!(sink.queued(), 0);
        assert_eq!(pump.discarded, queued);
        assert_eq!(pump.underruns(), 0);
    }

    #[test]
    fn sound_keeps_filling_while_nothing_consumes_it() {
        // A stalled consumer does not stop the producer; the queue is the only
        // bound.
        let (mut pump, sink) = pump(480_000, 1_920, 24_000);
        pump.retune(48_000, 1);
        pump.playing = true;
        pump.fill();
        let first = sink.queued();
        pump.fill();
        let second = sink.queued();
        assert!(first > 0 && second >= first);
        assert!(second <= sink.capacity());
    }

    #[test]
    fn the_end_is_reported_only_after_the_queue_drains() {
        let (mut pump, sink) = pump(2_000, 1_920, 24_000);
        pump.retune(48_000, 1);
        pump.playing = true;
        pump.fill();
        assert!(pump.exhausted);
        assert!(sink.queued() > 0);
        sink.play(sink.queued() as u64);
        assert_eq!(sink.queued(), 0);
        // The running thread turns this into `ended`; the pump itself only
        // states that nothing is left to produce.
        assert_eq!(pump.played(), 2_000);
    }

    #[test]
    fn the_device_starts_only_with_sound_behind_it() {
        let (mut pump, sink) = pump(100_000, 1_920, 24_000);
        pump.retune(48_000, 1);
        // Before a play command nothing is queued and the stream is idle.
        assert!(!sink.playing.load(Ordering::Relaxed));
        pump.playing = true;
        pump.fill();
        assert!(sink.queued() > 0);
        assert!(sink.playing.load(Ordering::Relaxed));
        assert_eq!(pump.underruns(), 0);
    }

    #[test]
    fn a_track_with_no_samples_never_starts_the_device() {
        let (mut pump, sink) = pump(0, 1_920, 24_000);
        pump.retune(48_000, 1);
        pump.playing = true;
        pump.fill();
        assert!(pump.exhausted);
        assert_eq!(sink.queued(), 0);
        assert!(!sink.playing.load(Ordering::Relaxed));
    }

    #[test]
    fn a_device_loss_counts_queued_samples_as_lost_not_discarded() {
        let (mut pump, sink) = pump(1_000_000, 1_920, 24_000);
        pump.retune(48_000, 1);
        pump.playing = true;
        pump.fill();
        let queued = sink.queued() as u64;
        assert!(queued > 0);
        pump.lost("test", 0, 0);
        assert_eq!(pump.lost_samples, queued);
        assert_eq!(pump.discarded, 0);
    }

    #[test]
    fn a_loss_after_a_seek_resumes_at_the_media_position() {
        let (mut pump, sink) = pump(2_000_000, 1_920, 24_000);
        pump.retune(48_000, 1);
        pump.playing = true;
        pump.fill();
        sink.play(10_000);
        // Seek to 500,000, then consume 4,800 device frames at the same rate.
        let ack = pump.position(0, 500_000, 1);
        assert_eq!(ack.sample, 500_000);
        sink.fill(4_800);
        sink.play(4_800);
        let played = pump.played();
        pump.lost("test", played, 0);
        let mut frame = AudioFrame::default();
        let block = pump
            .source
            .pull(0, &mut frame)
            .expect("pull")
            .expect("block");
        assert_eq!(block.sample, 504_800);
        assert_eq!(pump.repositions, 1);
    }
}
