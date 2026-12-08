//! A bounded conversion pipeline: a frame pool and persistent workers.
//!
//! Decoding stays on the caller's thread, because the decoder is stateful and
//! must see packets in order. Converting a decoded frame does not need that
//! order, so it runs on a small fixed set of workers and the caller presents the
//! results in frame order.
//!
//! Every stage is bounded. The pool owns a fixed number of frames, the job queue
//! has a fixed capacity, and a frame is only decoded into after the result that
//! carried it has come back. A worker converts one frame at a time; the pool
//! supplies the parallelism, so a conversion never starts threads of its own.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc::{Receiver, Sender, channel};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use lforge_bink2::VideoFrame;

use crate::pixel;

/// Default number of frames the pool may hold, in flight or idle.
pub const DEFAULT_FRAMES: usize = 6;
/// Default number of frames waiting to be converted.
pub const DEFAULT_QUEUE: usize = 4;

/// How many conversion workers an output size justifies.
///
/// Conversion is memory bound, so a few workers saturate the bus; more only
/// compete. The result never takes the last cores away from the rest of the
/// application, which keeps an archive search responsive during playback.
pub fn workers_for(target: Option<(u32, u32)>, native: (u32, u32)) -> usize {
    let (width, height) = target.unwrap_or(native);
    let pixels = u64::from(width) * u64::from(height);
    let sized = if pixels <= 256 * 1024 {
        1
    } else if pixels <= 1024 * 1024 {
        2
    } else {
        3
    };
    let cores = std::thread::available_parallelism().map_or(4, |cores| cores.get());
    sized.min(cores.saturating_sub(2).max(1)).max(1)
}

/// What the caller asks the pool to start with.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Config {
    pub workers: usize,
    pub frames: usize,
    pub queue: usize,
    /// Output size the frames are converted to, or `None` for their own size.
    pub target: Option<(u32, u32)>,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            workers: 2,
            frames: DEFAULT_FRAMES,
            queue: DEFAULT_QUEUE,
            target: None,
        }
    }
}

struct Job {
    generation: u64,
    index: u32,
    due: Duration,
    frame: VideoFrame,
    target: Option<(u32, u32)>,
    decode: Duration,
}

/// One converted frame on its way to presentation.
pub struct Converted {
    pub generation: u64,
    pub index: u32,
    /// Presentation time derived when the frame was decoded.
    pub due: Duration,
    /// The decoded frame, returned so it can be reused or repainted from.
    pub frame: VideoFrame,
    /// BGRA pixels, the order the window uploads.
    pub pixels: Vec<u8>,
    pub width: u32,
    pub height: u32,
    pub alpha: bool,
    pub decode: Duration,
    pub convert: Duration,
}

struct State {
    jobs: VecDeque<Job>,
    free: Vec<VideoFrame>,
    stopped: bool,
}

/// A persistent conversion pool over a fixed set of frames.
pub struct Converter {
    state: Arc<(Mutex<State>, Condvar)>,
    results: Receiver<Converted>,
    workers: Vec<JoinHandle<()>>,
    frames: usize,
    queue: usize,
    target: Option<(u32, u32)>,
    in_flight: Arc<AtomicUsize>,
}

impl Converter {
    pub fn start(config: Config) -> Self {
        let frames = config.frames.max(1);
        let queue = config.queue.max(1);
        let mut free = Vec::with_capacity(frames);
        for _ in 0..frames {
            free.push(VideoFrame::default());
        }
        let state = Arc::new((
            Mutex::new(State {
                jobs: VecDeque::with_capacity(queue),
                free,
                stopped: false,
            }),
            Condvar::new(),
        ));
        let in_flight = Arc::new(AtomicUsize::new(0));
        let (sender, results) = channel();
        let workers = (0..config.workers)
            .filter_map(|index| {
                let state = Arc::clone(&state);
                let sender: Sender<Converted> = sender.clone();
                std::thread::Builder::new()
                    .name(format!("video-convert-{index}"))
                    .spawn(move || work(&state, &sender))
                    .ok()
            })
            .collect();
        Self {
            state,
            results,
            workers,
            frames,
            queue,
            target: config.target,
            in_flight,
        }
    }

    /// Output size new jobs are converted to.
    pub fn target(&self) -> Option<(u32, u32)> {
        self.target
    }

    pub fn set_target(&mut self, target: Option<(u32, u32)>) {
        self.target = target;
    }

    /// Takes a free frame, waiting at most `timeout` for one to come back.
    ///
    /// `None` means every frame is in flight; the caller must not skip input to
    /// compensate, only wait.
    pub fn acquire(&self, timeout: Duration) -> Option<VideoFrame> {
        let (lock, ready) = &*self.state;
        let mut state = lock.lock().unwrap_or_else(|err| err.into_inner());
        let deadline = Instant::now() + timeout;
        loop {
            if let Some(frame) = state.free.pop() {
                return Some(frame);
            }
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return None;
            }
            let (next, _) = ready
                .wait_timeout(state, remaining)
                .unwrap_or_else(|err| err.into_inner());
            state = next;
        }
    }

    /// Returns a frame the caller no longer needs.
    pub fn recycle(&self, frame: VideoFrame) {
        let (lock, ready) = &*self.state;
        let mut state = lock.lock().unwrap_or_else(|err| err.into_inner());
        if state.free.len() < self.frames {
            state.free.push(frame);
            ready.notify_one();
        }
    }

    /// Queues one decoded frame. A full queue or a stopped pool gives the frame
    /// back (boxed, because a frame is much larger than a `Result` should be),
    /// so the caller keeps it rather than losing a decoded reference.
    pub fn submit(
        &self,
        generation: u64,
        index: u32,
        due: Duration,
        frame: VideoFrame,
        decode: Duration,
    ) -> Result<(), Box<VideoFrame>> {
        let (lock, ready) = &*self.state;
        let mut state = lock.lock().unwrap_or_else(|err| err.into_inner());
        if state.stopped || state.jobs.len() >= self.queue {
            return Err(Box::new(frame));
        }
        state.jobs.push_back(Job {
            generation,
            index,
            due,
            frame,
            target: self.target,
            decode,
        });
        self.in_flight.fetch_add(1, Ordering::AcqRel);
        ready.notify_one();
        Ok(())
    }

    /// Drops queued work of an earlier generation, returning how many jobs were
    /// dropped. Jobs already converting finish and are filtered by the caller.
    pub fn purge(&self) -> usize {
        let (lock, ready) = &*self.state;
        let mut state = lock.lock().unwrap_or_else(|err| err.into_inner());
        let dropped = state.jobs.len();
        while let Some(job) = state.jobs.pop_front() {
            if state.free.len() < self.frames {
                state.free.push(job.frame);
            }
            self.in_flight.fetch_sub(1, Ordering::AcqRel);
        }
        if dropped > 0 {
            ready.notify_all();
        }
        dropped
    }

    /// The next converted frame, if one has finished.
    pub fn try_next(&self) -> Option<Converted> {
        let converted = self.results.try_recv().ok()?;
        self.in_flight.fetch_sub(1, Ordering::AcqRel);
        Some(converted)
    }

    /// Frames submitted and not yet taken back.
    pub fn in_flight(&self) -> usize {
        self.in_flight.load(Ordering::Acquire)
    }

    /// Free frames the pool still holds.
    pub fn idle_frames(&self) -> usize {
        let (lock, _) = &*self.state;
        let state = lock.lock().unwrap_or_else(|err| err.into_inner());
        state.free.len()
    }

    /// Queued jobs, which is the pipeline's depth.
    pub fn queued(&self) -> usize {
        let (lock, _) = &*self.state;
        let state = lock.lock().unwrap_or_else(|err| err.into_inner());
        state.jobs.len()
    }
}

impl Drop for Converter {
    fn drop(&mut self) {
        {
            let (lock, ready) = &*self.state;
            let mut state = lock.lock().unwrap_or_else(|err| err.into_inner());
            state.stopped = true;
            state.jobs.clear();
            ready.notify_all();
        }
        for worker in self.workers.drain(..) {
            let _ = worker.join();
        }
    }
}

fn work(state: &Arc<(Mutex<State>, Condvar)>, results: &Sender<Converted>) {
    let (lock, ready) = &**state;
    loop {
        let job = {
            let mut guard = lock.lock().unwrap_or_else(|err| err.into_inner());
            loop {
                if let Some(job) = guard.jobs.pop_front() {
                    ready.notify_all();
                    break job;
                }
                if guard.stopped {
                    return;
                }
                guard = ready.wait(guard).unwrap_or_else(|err| err.into_inner());
            }
        };
        let started = Instant::now();
        let target = job
            .target
            .unwrap_or((job.frame.width(), job.frame.height()));
        let mut pixels = Vec::new();
        let converted = pixel::frame_to_bgra_scaled(&job.frame, &mut pixels, target, 1);
        let convert = started.elapsed();
        let (width, height) = converted.unwrap_or_default();
        // An unbounded channel is safe here: the job queue bounds how many
        // results can exist, so nothing is lost when the caller is busy.
        let _ = results.send(Converted {
            generation: job.generation,
            index: job.index,
            due: job.due,
            alpha: job.frame.has_alpha(),
            frame: job.frame,
            pixels,
            width,
            height,
            decode: job.decode,
            convert,
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use lforge_bink2::Plane;

    fn frame(value: u8) -> VideoFrame {
        VideoFrame::from_planes(
            4,
            2,
            vec![
                Plane {
                    rows: 2,
                    stride: 4,
                    data: vec![value; 8],
                },
                Plane {
                    rows: 1,
                    stride: 2,
                    data: vec![128; 2],
                },
                Plane {
                    rows: 1,
                    stride: 2,
                    data: vec![128; 2],
                },
            ],
        )
        .expect("frame")
    }

    fn wait_for(pool: &Converter, count: usize) -> Vec<Converted> {
        let mut out = Vec::new();
        let deadline = Instant::now() + Duration::from_secs(5);
        while out.len() < count {
            if let Some(converted) = pool.try_next() {
                out.push(converted);
            } else {
                assert!(Instant::now() < deadline, "no conversion arrived");
                std::thread::sleep(Duration::from_millis(2));
            }
        }
        out
    }

    #[test]
    fn conversions_keep_their_frame_identity_and_come_back_reusable() {
        let pool = Converter::start(Config {
            workers: 2,
            frames: 3,
            queue: 4,
            target: None,
        });
        for index in 0..3u32 {
            pool.submit(
                7,
                index,
                Duration::from_millis(u64::from(index)),
                frame(16 + index as u8),
                Duration::ZERO,
            )
            .expect("queued");
        }
        assert_eq!(pool.in_flight(), 3);
        let converted = wait_for(&pool, 3);
        let mut seen: Vec<u32> = converted.iter().map(|frame| frame.index).collect();
        seen.sort_unstable();
        assert_eq!(seen, vec![0, 1, 2]);
        for converted in converted {
            assert_eq!(converted.generation, 7);
            assert_eq!(converted.pixels.len(), 4 * 2 * 4);
            // BGRA of a limited-range grey: all three channels agree.
            assert_eq!(converted.pixels[0], converted.pixels[1]);
            assert_eq!(converted.pixels[1], converted.pixels[2]);
            assert_eq!(converted.pixels[3], 255);
            pool.recycle(converted.frame);
        }
        assert_eq!(pool.in_flight(), 0);
        assert_eq!(pool.idle_frames(), 3);
    }

    #[test]
    fn acquire_waits_while_every_frame_is_out_and_takes_a_recycled_one() {
        let pool = Converter::start(Config {
            workers: 0,
            frames: 1,
            queue: 1,
            target: None,
        });
        let only = pool.acquire(Duration::from_millis(200)).expect("one frame");
        assert!(pool.acquire(Duration::from_millis(20)).is_none());
        pool.recycle(only);
        assert!(pool.acquire(Duration::from_millis(200)).is_some());
    }

    #[test]
    fn a_full_queue_hands_the_frame_back_and_a_purge_returns_it() {
        let pool = Converter::start(Config {
            workers: 0,
            frames: 3,
            queue: 1,
            target: None,
        });
        pool.submit(0, 0, Duration::ZERO, frame(20), Duration::ZERO)
            .expect("queued");
        let rejected = pool
            .submit(0, 1, Duration::ZERO, frame(21), Duration::ZERO)
            .expect_err("a full queue hands the frame back");
        assert_eq!((rejected.width(), rejected.height()), (4, 2));
        pool.recycle(*rejected);
        assert_eq!(pool.queued(), 1);
        assert_eq!(pool.purge(), 1);
        assert_eq!(pool.queued(), 0);
        assert_eq!(pool.in_flight(), 0);
        assert_eq!(pool.idle_frames(), 3);
    }

    #[test]
    fn a_purge_drops_only_queued_work_and_frames_are_not_lost() {
        let pool = Converter::start(Config {
            workers: 0,
            frames: 2,
            queue: 2,
            target: None,
        });
        pool.submit(0, 0, Duration::ZERO, frame(20), Duration::ZERO)
            .expect("queued");
        pool.submit(0, 1, Duration::ZERO, frame(21), Duration::ZERO)
            .expect("queued");
        assert_eq!(pool.purge(), 2);
        assert_eq!(pool.idle_frames(), 2);
        assert_eq!(pool.in_flight(), 0);
    }

    #[test]
    fn a_target_size_is_converted_once_and_matches_the_scaler() {
        let pool = Converter::start(Config {
            workers: 1,
            frames: 1,
            queue: 1,
            target: Some((2, 1)),
        });
        pool.submit(0, 0, Duration::ZERO, frame(200), Duration::ZERO)
            .expect("queued");
        let converted = wait_for(&pool, 1).pop().expect("converted");
        assert_eq!((converted.width, converted.height), (2, 1));
        assert_eq!(converted.pixels.len(), 8);
        let mut expected = Vec::new();
        pixel::frame_to_bgra_scaled(&converted.frame, &mut expected, (2, 1), 1)
            .expect("expected conversion");
        assert_eq!(converted.pixels, expected);
    }

    #[test]
    fn an_odd_target_produces_exactly_its_byte_budget() {
        let pool = Converter::start(Config {
            workers: 1,
            frames: 1,
            queue: 1,
            target: Some((3, 3)),
        });
        pool.submit(0, 0, Duration::ZERO, frame(180), Duration::ZERO)
            .expect("queued");
        let converted = wait_for(&pool, 1).pop().expect("converted");
        assert_eq!((converted.width, converted.height), (3, 3));
        // One BGRA pixel is four bytes, so the result is bounded by the target
        // and never by the source.
        assert_eq!(converted.pixels.len(), 3 * 3 * 4);
        assert!(
            converted
                .pixels
                .chunks(4)
                .all(|pixel| pixel.len() == 4 && pixel[3] == 255)
        );
    }

    #[test]
    fn workers_scale_with_the_output_and_leave_cores_free() {
        assert_eq!(workers_for(None, (32, 32)), 1);
        assert!(workers_for(None, (3840, 2160)) >= 1);
        assert!(workers_for(None, (3840, 2160)) <= 3);
    }
}
