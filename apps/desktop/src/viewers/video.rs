//! The video player of one BK2 movie: surface, transport and timeline.
//!
//! A worker thread owns the decoding session and the audio device. The window
//! sends commands and renders the newest frame it was handed, so the UI thread
//! never touches the decoder and a stalled device cannot freeze the window.
//!
//! Frames are converted from limited range BT.601 4:2:0 to full range RGBA
//! because every observed payload stores that matrix. An alpha-carrying
//! payload keeps its alpha plane.

use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, Sender, SyncSender, TryRecvError};
use std::time::{Duration, Instant};

use gpui::{
    Bounds, Context, Entity, FocusHandle, KeyDownEvent, MouseButton, MouseDownEvent,
    MouseMoveEvent, Pixels, Point, Render, Task, Window, div, img, prelude::*, px, rgb,
};
use lforge_bink2::{AudioFrame, VideoFrame};
use lforge_media::Resampler;
use lforge_media::bink::{Info, Movie};
use lforge_rage9::kb2::Limits;

use crate::audio::{Output, Sink};
use crate::explorer::Explorer;
use crate::files::core_access::CoreAccess;
use crate::files::{self, Access};
use crate::ui;
use crate::ui::theme;

/// The largest payload the player will hold in memory.
///
/// The movie is read whole because the container's frame index is consulted at
/// arbitrary offsets while decoding and seeking, and the decoder session borrows
/// that buffer for its lifetime. The limit is therefore a memory budget, not a
/// format limit: the corpus maximum is 373,705,456 bytes (356 MiB), and a larger
/// entry is refused with its size rather than truncated. Raising it needs the
/// streaming work described in the notes, not a bigger number.
const MAX_MOVIE_BYTES: u64 = 400 << 20;
/// How often a status is published while nothing else changes.
const PUBLISH_INTERVAL: Duration = Duration::from_millis(100);
/// Sound queued ahead of the clock, so the device cannot run dry.
const AUDIO_LEAD_MS: u64 = 200;
/// Lateness that counts as a dropped frame rather than jitter.
const LATE_TOLERANCE: Duration = Duration::from_millis(100);
/// How long the picture area must hold still before buffers are rebuilt.
const CANVAS_DEBOUNCE: Duration = Duration::from_millis(200);

#[derive(Clone, Copy, PartialEq, Debug)]
enum Transport {
    Playing,
    Paused,
    Ended,
}

#[derive(Clone, Debug)]
struct Status {
    transport: Transport,
    frame: u32,
    total: u32,
    duration: Duration,
    tracks: usize,
    selected: usize,
    device: String,
    late: u64,
    errors: u64,
}

enum Command {
    Play,
    Pause,
    Stop,
    Seek(f64),
    Restart,
    Select(usize),
    Volume(f32),
    Mute(bool),
    /// The video content area in physical pixels.
    Canvas(u32, u32),
}

struct FrameEvent {
    image: Arc<gpui::RenderImage>,
    index: u32,
    alpha: bool,
}

struct Opened {
    info: Info,
    status: Status,
}

enum Message {
    Opened(Box<Opened>),
    Frame(Box<FrameEvent>),
    Status(Box<Status>),
    Failed(String),
}

enum State {
    Loading,
    Ready {
        status: Status,
        frame: Option<Arc<gpui::RenderImage>>,
        alpha: bool,
        info: Box<Info>,
    },
    Failed(String),
}

/// One audio track's decoding state inside the worker.
#[derive(Default)]
struct AudioTrack {
    frame: AudioFrame,
    pending: Vec<f32>,
    channels: u16,
}

pub struct VideoViewer {
    size: u64,
    state: State,
    commands: Option<Sender<Command>>,
    messages: Option<Receiver<Message>>,
    cancel: Arc<AtomicBool>,
    thread: Option<std::thread::JoinHandle<()>>,
    scrubbing: Option<f64>,
    surface: Bounds<Pixels>,
    timeline_area: Bounds<Pixels>,
    focus: FocusHandle,
    volume: f32,
    muted: bool,
    fullscreen: bool,
    /// Frames applied since the last throughput report.
    applied: u32,
    applied_since: Instant,
    /// The canvas size last sent to the worker, in physical pixels.
    canvas: Option<(u32, u32)>,
    /// A canvas size waiting out the debounce.
    pending_canvas: Option<(u32, u32)>,
    pending_since: Instant,
    /// Last window scale factor, so logical bounds become physical pixels.
    scale: f32,
    _ticker: Task<()>,
}

impl VideoViewer {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        root: PathBuf,
        resource: Arc<lforge_core::resource::ResourcePath>,
        _name: String,
        size: Option<u64>,
        core: Arc<CoreAccess>,
        access: Access,
        _explorer: Entity<Explorer>,
        cx: &mut Context<Self>,
    ) -> Self {
        let (outgoing, incoming) = std::sync::mpsc::channel();
        let (messages, received) = std::sync::mpsc::sync_channel(8);
        let cancel = Arc::new(AtomicBool::new(false));
        let thread = {
            let cancel = Arc::clone(&cancel);
            std::thread::Builder::new()
                .name("media-video".into())
                .spawn(move || run(root, resource, core, access, &incoming, &messages, &cancel))
                .ok()
        };

        let poll = cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor()
                    .timer(Duration::from_millis(16))
                    .await;
                let keep = this
                    .update(cx, |viewer, cx| viewer.poll(cx))
                    .unwrap_or(false);
                if !keep {
                    break;
                }
            }
        });

        Self {
            size: size.unwrap_or(0),
            state: State::Loading,
            commands: Some(outgoing),
            messages: Some(received),
            cancel,
            thread,
            scrubbing: None,
            surface: Bounds::default(),
            timeline_area: Bounds::default(),
            focus: cx.focus_handle(),
            volume: 1.0,
            muted: false,
            fullscreen: false,
            applied: 0,
            applied_since: Instant::now(),
            canvas: None,
            pending_canvas: None,
            pending_since: Instant::now(),
            scale: 1.0,
            _ticker: poll,
        }
    }

    /// Takes every message the worker published since the last tick.
    fn poll(&mut self, cx: &mut Context<Self>) -> bool {
        self.sync_canvas();
        if self.messages.is_none() {
            return false;
        }
        let mut changed = false;
        let mut disconnected = false;
        while let Some(received) = self.messages.as_ref().map(|messages| messages.try_recv()) {
            match received {
                Ok(message) => {
                    self.apply(message, cx);
                    changed = true;
                }
                Err(std::sync::mpsc::TryRecvError::Empty) => break,
                Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                    disconnected = true;
                    break;
                }
            }
        }
        if changed {
            cx.notify();
        }
        if self.applied > 0 && self.applied_since.elapsed() >= Duration::from_secs(5) {
            let seconds = self.applied_since.elapsed().as_secs_f64();
            log::debug!(
                "ui applied {} frames in {:.2}s ({:.1} fps)",
                self.applied,
                seconds,
                f64::from(self.applied) / seconds
            );
            self.applied = 0;
            self.applied_since = Instant::now();
        }
        !disconnected
    }

    /// Sends the video content area to the worker once it stops moving.
    ///
    /// The area is the picture's own bounds in physical pixels, so letterboxing
    /// and the transport row are excluded and a scaled display is accounted for.
    /// A size is only sent after the debounce, and a paused movie repaints at
    /// the new size instead of waiting for the next frame.
    fn sync_canvas(&mut self) {
        let width = f32::from(self.surface.size.width) * self.scale;
        let height = f32::from(self.surface.size.height) * self.scale;
        if width < 1.0 || height < 1.0 {
            return;
        }
        let wanted = (
            width.round().clamp(1.0, u32::MAX as f32) as u32,
            height.round().clamp(1.0, u32::MAX as f32) as u32,
        );
        if Some(wanted) == self.canvas {
            self.pending_canvas = None;
            return;
        }
        if self.pending_canvas == Some(wanted) {
            if self.pending_since.elapsed() < CANVAS_DEBOUNCE {
                return;
            }
        } else {
            self.pending_canvas = Some(wanted);
            self.pending_since = Instant::now();
            return;
        }
        self.canvas = Some(wanted);
        self.pending_canvas = None;
        self.send(Command::Canvas(wanted.0, wanted.1));
    }
    fn apply(&mut self, message: Message, cx: &mut Context<Self>) {
        match message {
            Message::Failed(reason) => self.state = State::Failed(reason),
            Message::Opened(opened) => {
                self.state = State::Ready {
                    status: opened.status,
                    frame: None,
                    alpha: false,
                    info: Box::new(opened.info),
                };
            }
            Message::Frame(event) => {
                self.applied = self.applied.saturating_add(1);
                if let State::Ready {
                    frame: shown,
                    status,
                    alpha,
                    ..
                } = &mut self.state
                {
                    status.frame = event.index;
                    *alpha = event.alpha;
                    let previous = shown.replace(event.image);
                    // Each presentation is a new image id, and the renderer keeps
                    // an atlas entry per id until it is released.
                    if let Some(previous) = previous {
                        cx.drop_image(previous, None);
                    }
                }
            }
            Message::Status(status) => {
                if let State::Ready { status: shown, .. } = &mut self.state {
                    *shown = *status;
                }
            }
        }
    }

    fn send(&self, command: Command) {
        if let Some(commands) = &self.commands {
            let _ = commands.send(command);
        }
    }

    fn seek_to(&mut self, ratio: f64, cx: &mut Context<Self>) {
        self.scrubbing = None;
        self.send(Command::Seek(ratio.clamp(0.0, 1.0)));
        cx.notify();
    }

    fn set_volume(&mut self, volume: f32, cx: &mut Context<Self>) {
        self.volume = volume.clamp(0.0, 1.0);
        self.send(Command::Volume(self.volume));
        cx.notify();
    }

    fn toggle_mute(&mut self, cx: &mut Context<Self>) {
        self.muted = !self.muted;
        self.send(Command::Mute(self.muted));
        cx.notify();
    }

    fn toggle_fullscreen(&mut self, window: &mut Window) {
        window.toggle_fullscreen();
        self.fullscreen = !self.fullscreen;
    }

    /// Space plays or pauses, Escape leaves fullscreen.
    fn key_down(&mut self, event: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        match event.keystroke.key.as_str() {
            "escape" if self.fullscreen => self.toggle_fullscreen(window),
            "space" => {
                if let State::Ready { status, .. } = &self.state {
                    let command = match status.transport {
                        Transport::Playing => Command::Pause,
                        Transport::Paused => Command::Play,
                        Transport::Ended => Command::Restart,
                    };
                    self.send(command);
                }
            }
            _ => return,
        }
        cx.notify();
    }
}

impl Drop for VideoViewer {
    fn drop(&mut self) {
        self.cancel.store(true, Ordering::Relaxed);
        self.commands = None;
        // The worker never blocks on publication, so the join is bounded by one
        // decode and the thread cannot outlive the window.
        self.messages = None;
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

fn time_label(seconds: f64) -> String {
    let total = seconds.max(0.0).round() as u64;
    format!("{}:{:02}", total / 60, total % 60)
}

/// Opens the video player for one archive entry.
#[allow(clippy::too_many_arguments)]
pub fn open(
    root_file: PathBuf,
    resource: Arc<lforge_core::resource::ResourcePath>,
    label: String,
    total: Option<u64>,
    core: Arc<CoreAccess>,
    access: Access,
    explorer: Entity<Explorer>,
    cx: &mut gpui::App,
) {
    let title = label.clone();
    let options = crate::explorer::window_options(&title, gpui::size(px(960.), px(640.)), cx);
    if let Err(err) = cx.open_window(options, |window, cx| {
        ui::close_through_gpui(window, cx);
        cx.new(|cx| {
            VideoViewer::new(
                root_file, resource, label, total, core, access, explorer, cx,
            )
        })
    }) {
        log::error!("failed to open the video player: {err:#}");
    }
}

impl Render for VideoViewer {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.scale = window.scale_factor();

        // The window's keys belong to the viewer as soon as it opens, so Space
        // and Escape work before anything has been clicked.
        if window.focused(cx).is_none() {
            let focus = self.focus.clone();
            window.defer(cx, move |window, cx| window.focus(&focus, cx));
        }

        let base = div()
            .size_full()
            .flex()
            .flex_col()
            .bg(rgb(theme::BACKGROUND))
            .text_color(rgb(theme::TEXT))
            .font_family(theme::UI_FONT)
            .text_sm()
            .track_focus(&self.focus)
            .on_key_down(cx.listener(Self::key_down));

        match &self.state {
            State::Loading => base.child(ui::centered_message("Reading the movie…", None)),
            State::Failed(reason) => base.child(ui::centered_message(
                "This movie cannot be played.",
                Some(reason.clone()),
            )),
            State::Ready {
                status,
                frame,
                info,
                alpha,
            } => {
                let aspect = f64::from(info.width) / f64::from(info.height).max(1.0);
                let (fit_width, fit_height) = fit(self.surface.size, aspect);

                let picture = match frame {
                    Some(image) => div()
                        .w(px(fit_width))
                        .h(px(fit_height))
                        .child(img(image.clone()).size_full())
                        .into_any_element(),
                    None => ui::centered_message("Decoding…", None),
                };

                let index = self.scrubbing.unwrap_or_else(|| {
                    if status.total == 0 {
                        0.0
                    } else {
                        f64::from(status.frame) / f64::from(status.total)
                    }
                });
                let position = index * status.duration.as_secs_f64();
                let play_label = match status.transport {
                    Transport::Playing => "Pause",
                    Transport::Paused => "Play",
                    Transport::Ended => "Restart",
                };
                let viewer = cx.entity();
                let bar_width = f32::from(self.timeline_area.size.width);

                let timeline = div()
                    .flex_1()
                    .h(px(16.))
                    .cursor_pointer()
                    .on_children_prepainted({
                        let viewer = cx.entity();
                        move |bounds, _, cx| {
                            if let Some(bounds) = bounds.first() {
                                viewer.update(cx, |viewer, _| viewer.timeline_area = *bounds);
                            }
                        }
                    })
                    .id("video-timeline")
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(|viewer, event: &MouseDownEvent, _, cx| {
                            let ratio = ratio_at(event.position, viewer.timeline_area);
                            viewer.seek_to(ratio, cx);
                        }),
                    )
                    .on_mouse_move(cx.listener(|viewer, event: &MouseMoveEvent, _, cx| {
                        if event.pressed_button != Some(MouseButton::Left) {
                            return;
                        }
                        let ratio = ratio_at(event.position, viewer.timeline_area);
                        viewer.seek_to(ratio, cx);
                    }))
                    .child(
                        div().size_full().rounded_sm().bg(rgb(theme::BORDER)).child(
                            div()
                                .h_full()
                                .w(px(bar_width * index as f32))
                                .rounded_sm()
                                .bg(rgb(theme::ACCENT)),
                        ),
                    );

                let tracks: Vec<_> = (0..status.tracks)
                    .map(|track| {
                        let label = format!("Track {}", info.tracks[track].id);
                        let active = track == status.selected;
                        let viewer = viewer.clone();
                        div()
                            .id(("video-track", track))
                            .px_2()
                            .py_1()
                            .rounded_sm()
                            .cursor_pointer()
                            .when(active, |element| element.bg(rgb(theme::SELECTION)))
                            .on_click(move |_, _, cx| {
                                viewer.update(cx, |viewer, cx| {
                                    viewer.send(Command::Select(track));
                                    cx.notify();
                                });
                            })
                            .child(label)
                    })
                    .collect();

                let info_line = format!(
                    "{}×{}  │  {} frames  │  {:.0} fps  │  {} tracks",
                    info.width,
                    info.height,
                    status.total,
                    info.rate.unwrap_or(0.0),
                    status.tracks
                );

                base.child(
                    div()
                        .flex_1()
                        .min_h(px(0.))
                        .on_children_prepainted({
                            let viewer = cx.entity();
                            move |bounds, _, cx| {
                                if let Some(bounds) = bounds.first() {
                                    viewer.update(cx, |viewer, _| viewer.surface = *bounds);
                                }
                            }
                        })
                        .child(
                            div()
                                .size_full()
                                .flex()
                                .items_center()
                                .justify_center()
                                .when(*alpha, |element| element.bg(rgb(theme::VIEWPORT)))
                                .child(picture),
                        ),
                )
                .child(
                    div()
                        .flex()
                        .flex_col()
                        .gap_1()
                        .p_3()
                        .border_t_1()
                        .border_color(rgb(theme::BORDER))
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .gap_2()
                                .child(ui::button("video-play", play_label).on_click(cx.listener(
                                    |viewer, _, _, cx| {
                                        if let State::Ready { status, .. } = &viewer.state {
                                            let command = match status.transport {
                                                Transport::Playing => Command::Pause,
                                                Transport::Paused => Command::Play,
                                                Transport::Ended => Command::Restart,
                                            };
                                            viewer.send(command);
                                        }
                                        cx.notify();
                                    },
                                )))
                                .child(ui::button("video-stop", "Stop").on_click(cx.listener(
                                    |viewer, _, _, cx| {
                                        viewer.send(Command::Stop);
                                        cx.notify();
                                    },
                                )))
                                .child(ui::button("video-restart", "Restart").on_click(
                                    cx.listener(|viewer, _, _, cx| {
                                        viewer.send(Command::Restart);
                                        cx.notify();
                                    }),
                                ))
                                .child(div().w(px(80.)).child(format!(
                                    "{} / {}",
                                    time_label(position),
                                    time_label(status.duration.as_secs_f64())
                                )))
                                .child(timeline)
                                .child(
                                    ui::button(
                                        "video-mute",
                                        if self.muted { "Unmute" } else { "Mute" },
                                    )
                                    .on_click(cx.listener(
                                        |viewer, _, _, cx| {
                                            viewer.toggle_mute(cx);
                                        },
                                    )),
                                )
                                .child(ui::button("video-volume-down", "−").on_click(cx.listener(
                                    |viewer, _, _, cx| {
                                        let volume = (viewer.volume - 0.1).max(0.0);
                                        viewer.set_volume(volume, cx);
                                    },
                                )))
                                .child(
                                    div()
                                        .w(px(34.))
                                        .child(format!("{:.0}%", self.volume * 100.0)),
                                )
                                .child(ui::button("video-volume-up", "+").on_click(cx.listener(
                                    |viewer, _, _, cx| {
                                        let volume = (viewer.volume + 0.1).min(1.0);
                                        viewer.set_volume(volume, cx);
                                    },
                                )))
                                .child(
                                    ui::button(
                                        "video-fullscreen",
                                        if self.fullscreen {
                                            "Leave Fullscreen"
                                        } else {
                                            "Fullscreen"
                                        },
                                    )
                                    .on_click(cx.listener(
                                        |viewer, _, window, cx| {
                                            viewer.toggle_fullscreen(window);
                                            cx.notify();
                                        },
                                    )),
                                )
                                .children(tracks),
                        )
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .gap_3()
                                .text_color(rgb(theme::TEXT_MUTED))
                                .child(info_line)
                                .child(format!("{} bytes", self.size))
                                .child(if status.device.is_empty() {
                                    "No audio device".to_string()
                                } else {
                                    format!("Audio: {}", status.device)
                                })
                                .when(status.late > 0, |element| {
                                    element.child(format!("{} late frames", status.late))
                                })
                                .when(status.errors > 0, |element| {
                                    element.child(format!("{} decode errors", status.errors))
                                }),
                        ),
                )
            }
        }
    }
}

fn fit(available: gpui::Size<Pixels>, aspect: f64) -> (f32, f32) {
    let width = f32::from(available.width);
    let height = f32::from(available.height);
    if width <= 0.0 || height <= 0.0 {
        return (0.0, 0.0);
    }
    let candidate = (width, width / aspect as f32);
    if candidate.1 <= height {
        candidate
    } else {
        (height * aspect as f32, height)
    }
}

fn ratio_at(position: Point<Pixels>, surface: Bounds<Pixels>) -> f64 {
    let width = f32::from(surface.size.width);
    if width <= 0.0 {
        return 0.0;
    }
    let offset = f32::from(position.x) - f32::from(surface.origin.x);
    f64::from((offset / width).clamp(0.0, 1.0))
}

/// Converts one frame into RGBA at the output size, scaling in the same pass.
fn convert(
    frame: &VideoFrame,
    out: &mut Vec<u8>,
    output: Option<(u32, u32)>,
) -> Result<(u32, u32), String> {
    let target = output.unwrap_or((frame.width(), frame.height()));
    lforge_media::pixel::frame_to_rgba_scaled(
        frame,
        out,
        target,
        lforge_media::pixel::DEFAULT_THREADS,
    )
    .ok_or_else(|| "the decoded frame has no usable planes".to_string())
}

/// Media time of the picture on screen.
///
/// The audio device is the clock whenever it consumes samples, because the
/// sound cannot be retimed without being heard; the monotonic clock covers a
/// movie with no device. `start` fixes the origin at the given media time.
struct Clock {
    time_base: Duration,
    played_base: u64,
    wall_base: Instant,
}

impl Clock {
    fn new() -> Self {
        Self {
            time_base: Duration::ZERO,
            played_base: 0,
            wall_base: Instant::now(),
        }
    }

    fn start(&mut self, at: Duration, sink: Option<&dyn Sink>) {
        self.time_base = at;
        self.played_base = sink.map_or(0, |sink| sink.played());
        self.wall_base = Instant::now();
    }

    fn read(&self, sink: Option<&dyn Sink>) -> Duration {
        let elapsed = self.time_base + self.wall_base.elapsed();
        let Some(sink) = sink else { return elapsed };
        // A device with nothing left to play cannot advance the clock. The end
        // of a movie, or a stopped device, would otherwise hold the last frames
        // forever; the monotonic clock carries them instead.
        if sink.queued() == 0 {
            return elapsed;
        }
        let rate = f64::from(sink.rate()).max(1.0);
        let played = sink.played().saturating_sub(self.played_base) as f64 / rate;
        self.time_base + Duration::from_secs_f64(played)
    }
}

/// Sends what the device queue refused and reports whether it can take a whole
/// record. At most one record plus a partial tail is ever held, so a stalled
/// device delays audio instead of growing the buffer.
fn drain_audio(sink: &dyn Sink, audio: &mut AudioTrack, pushed: &mut u64) -> bool {
    if !audio.pending.is_empty() {
        let accepted = sink.push(&audio.pending);
        let consumed = (accepted * usize::from(audio.channels)).min(audio.pending.len());
        audio.pending.drain(..consumed);
        *pushed += accepted as u64;
    }
    audio.pending.is_empty() && sink.queued() < sink.capacity() / 2
}

/// How much of the source resolution the picture is produced at.
///
/// The canvas decides by default. `Original` and a pixel bound exist so an
/// acceptance run can hold the output fixed; `LFORGE_BK2_OUTPUT` selects them
/// (`original`, or a bound such as `720`), and anything else means auto.
#[derive(Clone, Copy, PartialEq, Debug)]
enum OutputPolicy {
    Auto,
    Original,
    Bound(u32),
}

impl OutputPolicy {
    fn from_env() -> Self {
        match std::env::var("LFORGE_BK2_OUTPUT").ok().as_deref() {
            Some("original") => Self::Original,
            Some(value) => value.parse().map(Self::Bound).unwrap_or(Self::Auto),
            None => Self::Auto,
        }
    }

    /// Output size for a canvas, or `None` when the source size is kept.
    fn size(self, width: u32, height: u32, canvas: Option<(u32, u32)>) -> Option<(u32, u32)> {
        let native = (width, height);
        let limit = match self {
            Self::Original => return None,
            Self::Auto => canvas.unwrap_or(native),
            Self::Bound(bound) => {
                let canvas = canvas.unwrap_or(native);
                (canvas.0.min(bound), canvas.1.min(bound))
            }
        };
        let size = lforge_media::pixel::canvas_size(width, height, limit);
        if size == native { None } else { Some(size) }
    }
}

/// One frame handed to the window, with what it cost to produce.
struct Presented {
    index: u32,
    decode: Duration,
    convert: Duration,
}

/// Decodes the next frame, converts it and hands it to the window.
fn present(
    movie: &mut Movie<'_>,
    frame: &mut VideoFrame,
    rgba: &mut Vec<u8>,
    output: Option<(u32, u32)>,
    status: &mut Status,
    messages: &SyncSender<Message>,
) -> Result<Presented, String> {
    let started = Instant::now();
    let index = movie
        .decode_next(frame)
        .map_err(|error| error.to_string())?;
    let decode = started.elapsed();
    let started = Instant::now();
    let (width, height) = convert(frame, rgba, output)?;
    let image = files::images::render_rgba(std::mem::take(rgba), width, height)?;
    let convert = started.elapsed();
    // A frame the queue cannot take is a presentation delay, and is counted.
    if messages
        .try_send(Message::Frame(Box::new(FrameEvent {
            image,
            index,
            alpha: frame.has_alpha(),
        })))
        .is_err()
    {
        status.late += 1;
    }
    status.frame = index;
    Ok(Presented {
        index,
        decode,
        convert,
    })
}

/// Converts the frame already decoded at a new output size.
///
/// A canvas change must show something before the next frame is decoded, and
/// while paused there is no next frame at all, so the held frame is converted
/// again rather than advancing the movie.
fn repaint(
    frame: &VideoFrame,
    rgba: &mut Vec<u8>,
    output: Option<(u32, u32)>,
    index: u32,
    messages: &SyncSender<Message>,
) -> Result<(), String> {
    if frame.width() == 0 || frame.height() == 0 {
        return Ok(());
    }
    let (width, height) = convert(frame, rgba, output)?;
    let image = files::images::render_rgba(std::mem::take(rgba), width, height)?;
    let _ = messages.try_send(Message::Frame(Box::new(FrameEvent {
        image,
        index,
        alpha: frame.has_alpha(),
    })));
    Ok(())
}

fn run(
    root: PathBuf,
    resource: Arc<lforge_core::resource::ResourcePath>,
    core: Arc<CoreAccess>,
    access: Access,
    commands: &Receiver<Command>,
    messages: &SyncSender<Message>,
    cancel: &AtomicBool,
) {
    let _ = &access;
    let bytes = match core
        .read(&root, resource.as_ref(), MAX_MOVIE_BYTES, cancel)
        .map_err(|error| error.to_string())
    {
        Ok(bytes) => bytes,
        Err(reason) => {
            let _ = messages.try_send(Message::Failed(reason));
            return;
        }
    };
    let mut movie = match Movie::open(&bytes, &Limits::default()) {
        Ok(movie) => movie,
        Err(reason) => {
            let _ = messages.try_send(Message::Failed(reason.to_string()));
            return;
        }
    };
    let info = movie.info().clone();
    // Resolution policy: the canvas decides by default, and an override keeps a
    // native or capped output for acceptance runs of a fixed size.
    let policy = OutputPolicy::from_env();
    let mut output = policy.size(info.width, info.height, None);
    log::debug!(
        "decoder {}",
        if lforge_bink2::is_available() {
            lforge_bink2::version()
        } else {
            "unavailable".to_string()
        }
    );

    let mut sink: Option<Box<dyn Sink>> = None;
    let mut resampler: Option<Resampler> = None;
    let mut selected = 0usize;
    let mut audio = AudioTrack::default();
    if let Some(track) = info.tracks.first()
        && let Ok(output) = Output::open(u32::from(track.rate))
    {
        audio.channels = track.channels;
        // The device decides the rate it consumes; the track's own rate is
        // converted to it instead of being played at the wrong speed.
        resampler = Some(Resampler::new(
            u32::from(track.rate),
            output.rate(),
            track.channels,
        ));
        sink = Some(Box::new(output));
    }

    let mut status = Status {
        transport: Transport::Paused,
        frame: 0,
        total: info.frame_count,
        duration: info.duration(),
        tracks: info.tracks.len(),
        selected,
        device: sink
            .as_ref()
            .map(|sink| sink.name().to_string())
            .unwrap_or_default(),
        late: 0,
        errors: 0,
    };
    let announce = |status: &Status| {
        let _ = messages.try_send(Message::Status(Box::new(status.clone())));
    };
    let _ = messages.try_send(Message::Opened(Box::new(Opened {
        info: info.clone(),
        status: status.clone(),
    })));

    let mut frame = VideoFrame::default();
    let mut scratch = VideoFrame::default();
    let mut rgba = Vec::new();
    let mut clock = Clock::new();
    let mut audio_cursor = 0u32;
    let mut pushed_frames = 0u64;
    let mut published = Instant::now();
    let mut stalls = 0u64;
    let mut decode_total = Duration::ZERO;
    let mut convert_total = Duration::ZERO;
    let mut staged = 0u32;
    let mut last_transport = status.transport;
    let mut last_selected = status.selected;

    // The opening picture is decoded without starting playback, so the window
    // shows the movie and stays silent until the transport is started.
    if let Err(reason) = present(
        &mut movie,
        &mut frame,
        &mut rgba,
        output,
        &mut status,
        messages,
    ) {
        log::error!("worker stopped: {reason}");
        let _ = messages.try_send(Message::Failed(reason));
        return;
    }
    announce(&status);

    loop {
        if cancel.load(Ordering::Relaxed) {
            log::debug!("worker stopped: cancelled");
            return;
        }
        let mut seek_to: Option<f64> = None;
        loop {
            match commands.try_recv() {
                Ok(Command::Play) => {
                    if status.transport != Transport::Playing {
                        status.transport = Transport::Playing;
                        // The sound resumes with the picture on screen.
                        audio_cursor = status.frame;
                        clock.start(info.time_of(movie.position()), sink.as_deref());
                        if let Some(sink) = &sink {
                            sink.set_playing(true);
                        }
                    }
                }
                Ok(Command::Pause) => {
                    status.transport = Transport::Paused;
                    if let Some(sink) = &sink {
                        sink.set_playing(false);
                    }
                }
                Ok(Command::Restart) => {
                    seek_to = Some(0.0);
                    status.transport = Transport::Playing;
                }
                Ok(Command::Stop) => {
                    seek_to = Some(0.0);
                    status.transport = Transport::Paused;
                    if let Some(sink) = &sink {
                        sink.set_playing(false);
                    }
                }
                Ok(Command::Seek(ratio)) => seek_to = Some(ratio),
                Ok(Command::Select(track)) => {
                    if track < info.tracks.len() {
                        selected = track;
                        status.selected = track;
                        audio.pending.clear();
                        audio.frame = AudioFrame::default();
                        if let Some(resampler) = resampler.as_mut() {
                            resampler.reset();
                        }
                        audio_cursor = status.frame;
                        if let Some(sink) = &sink {
                            sink.clear();
                        }
                        clock.start(info.time_of(movie.position()), sink.as_deref());
                    }
                }
                Ok(Command::Volume(volume)) => {
                    if let Some(sink) = &sink {
                        sink.set_volume(volume);
                    }
                }
                Ok(Command::Mute(muted)) => {
                    if let Some(sink) = &sink {
                        sink.set_muted(muted);
                    }
                }
                Ok(Command::Canvas(width, height)) => {
                    let wanted = policy.size(info.width, info.height, Some((width, height)));
                    if wanted != output {
                        output = wanted;
                        if let Err(reason) =
                            repaint(&frame, &mut rgba, output, status.frame, messages)
                        {
                            log::error!("worker stopped: {reason}");
                            let _ = messages.try_send(Message::Failed(reason));
                            return;
                        }
                        log::debug!(
                            "canvas {}x{} -> output {:?} of {}x{}",
                            width,
                            height,
                            output,
                            info.width,
                            info.height
                        );
                    }
                }
                Err(TryRecvError::Empty) => break,
                Err(TryRecvError::Disconnected) => {
                    log::debug!("worker stopped: commands closed");
                    return;
                }
            }
        }

        if status.transport != last_transport || status.selected != last_selected {
            if status.transport != last_transport {
                log::debug!(
                    "transport {:?} -> {:?} at frame {}",
                    last_transport,
                    status.transport,
                    status.frame
                );
                last_transport = status.transport;
            }
            last_selected = status.selected;
            // The window draws the transport from published state, so a change
            // a command just made is published before the next frame.
            announce(&status);
        }

        if let Some(ratio) = seek_to {
            let target = ((ratio * f64::from(info.frame_count)).round() as u32)
                .min(info.frame_count.saturating_sub(1));
            match movie.seek(target, &mut scratch) {
                Ok(target) => status.frame = target,
                Err(reason) => {
                    log::error!("worker stopped: seek {reason}");
                    status.errors += 1;
                    announce(&status);
                    let _ = messages.try_send(Message::Failed(reason.to_string()));
                    return;
                }
            }
            audio.pending.clear();
            if let Some(resampler) = resampler.as_mut() {
                resampler.reset();
            }
            audio_cursor = movie.position();
            if let Some(sink) = &sink {
                sink.clear();
            }
            clock.start(info.time_of(movie.position()), sink.as_deref());
            if status.transport == Transport::Playing
                && let Some(sink) = &sink
            {
                sink.set_playing(true);
            }
            // A seek out of the end is a position the transport can resume from.
            if status.transport == Transport::Ended {
                status.transport = Transport::Paused;
            }
            // While paused nothing else decodes, so the frame moved to is shown here.
            if status.transport != Transport::Playing {
                match present(
                    &mut movie,
                    &mut frame,
                    &mut rgba,
                    output,
                    &mut status,
                    messages,
                ) {
                    Ok(presented) => status.frame = presented.index,
                    Err(reason) => {
                        log::error!("worker stopped: {reason}");
                        status.errors += 1;
                        announce(&status);
                        let _ = messages.try_send(Message::Failed(reason));
                        return;
                    }
                }
            }
            announce(&status);
            published = Instant::now();
            continue;
        }

        if status.transport != Transport::Playing {
            std::thread::sleep(Duration::from_millis(20));
            continue;
        }

        if movie.position() >= info.frame_count {
            status.transport = Transport::Ended;
            if let Some(sink) = &sink {
                sink.set_playing(false);
            }
            announce(&status);
            continue;
        }

        // The device is the clock, so it must never run dry: queue the sound of
        // upcoming frames until the queue holds the lead, whatever the picture
        // is doing. Without this the clock stops with the queue and the picture
        // waits for a time that cannot arrive.
        if let Some(sink) = sink.as_deref() {
            let lead = Duration::from_millis(AUDIO_LEAD_MS);
            let rate = f64::from(sink.rate()).max(1.0);
            let mut guard = 0u32;
            while audio_cursor < info.frame_count && guard < 64 {
                let queued = Duration::from_secs_f64(sink.queued() as f64 / rate);
                if queued >= lead
                    || !audio.pending.is_empty()
                        && !drain_audio(sink, &mut audio, &mut pushed_frames)
                {
                    break;
                }
                if info.tracks.is_empty() {
                    break;
                }
                if let Ok(samples) = movie.decode_audio(selected, audio_cursor, &mut audio.frame)
                    && samples > 0
                {
                    match resampler.as_mut() {
                        Some(resampler) => resampler.process(&audio.frame.data, &mut audio.pending),
                        None => audio.pending.extend_from_slice(&audio.frame.data),
                    }
                    drain_audio(sink, &mut audio, &mut pushed_frames);
                }
                audio_cursor += 1;
                guard += 1;
            }
        }

        // Hold the decoder back until the frame is due, so presentation follows
        // the clock rather than the decoder's speed.
        let index = movie.position();
        let due = info.time_of(index);
        let now = clock.read(sink.as_deref());
        if due > now + Duration::from_millis(2) {
            stalls += 1;
            if stalls.is_multiple_of(200) {
                log::debug!(
                    "waiting: index={index} due={:.3} now={:.3} played={} queued={}",
                    due.as_secs_f64(),
                    now.as_secs_f64(),
                    sink.as_deref().map_or(0, |sink| sink.played()),
                    sink.as_deref().map_or(0, |sink| sink.queued())
                );
            }
            std::thread::sleep((due - now).min(Duration::from_millis(20)));
            continue;
        }
        stalls = 0;

        let presented = match present(
            &mut movie,
            &mut frame,
            &mut rgba,
            output,
            &mut status,
            messages,
        ) {
            Ok(presented) => presented,
            Err(reason) => {
                log::error!("worker stopped: {reason}");
                status.errors += 1;
                announce(&status);
                let _ = messages.try_send(Message::Failed(reason));
                return;
            }
        };
        decode_total += presented.decode;
        convert_total += presented.convert;
        staged = staged.saturating_add(1);
        let shown = clock.read(sink.as_deref());
        if shown > due + LATE_TOLERANCE {
            status.late += 1;
        }
        if index % 30 == 0 {
            let drift = shown.as_secs_f64() - due.as_secs_f64();
            log::debug!(
                "frame {index} drift_ms={:.1} late={}",
                drift * 1000.0,
                status.late
            );
        }
        // Decode and conversion share the worker thread, so their cost is the
        // worker's own throughput; what the window paints is counted separately.
        if staged >= 150 {
            let count = f64::from(staged);
            log::debug!(
                "stage decode_ms={:.2} convert_ms={:.2} over {staged} frames",
                decode_total.as_secs_f64() * 1000.0 / count,
                convert_total.as_secs_f64() * 1000.0 / count
            );
            decode_total = Duration::ZERO;
            convert_total = Duration::ZERO;
            staged = 0;
        }
        if index % 150 == 0
            && let Some(sink) = sink.as_deref()
        {
            log::debug!(
                "audio pushed={} played={} queued={} track={} device={} seconds={:.2}",
                pushed_frames,
                sink.played(),
                sink.queued(),
                info.tracks.get(selected).map_or(0, |track| track.rate),
                sink.rate(),
                due.as_secs_f64()
            );
        }
        if published.elapsed() >= PUBLISH_INTERVAL {
            published = Instant::now();
            announce(&status);
        }
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    use lforge_bink2::Plane;

    fn frame(luma: &[u8], chroma: (u8, u8)) -> VideoFrame {
        let planes = vec![
            Plane {
                rows: 2,
                stride: 2,
                data: luma.to_vec(),
            },
            Plane {
                rows: 1,
                stride: 1,
                data: vec![chroma.0],
            },
            Plane {
                rows: 1,
                stride: 1,
                data: vec![chroma.1],
            },
        ];
        VideoFrame::from_planes(2, 2, planes).expect("planes")
    }

    #[test]
    fn black_and_white_land_on_the_full_range_ends() {
        let mut rgba = Vec::new();
        let black = frame(&[16, 16, 16, 16], (128, 128));
        convert(&black, &mut rgba, None).expect("converted");
        assert_eq!(&rgba[..4], &[0, 0, 0, 255]);
        let white = frame(&[235, 235, 235, 235], (128, 128));
        convert(&white, &mut rgba, None).expect("converted");
        assert_eq!(&rgba[..4], &[255, 255, 255, 255]);
    }

    #[test]
    fn a_aspect_fit_keeps_the_picture_inside_the_surface() {
        let (width, height) = fit(gpui::size(px(1000.), px(1000.)), 16.0 / 9.0);
        assert!((width - 1000.0).abs() < 0.01);
        assert!((height - 562.5).abs() < 0.01);
        let (width, height) = fit(gpui::size(px(1000.), px(400.)), 16.0 / 9.0);
        assert!((width - 711.11).abs() < 0.02);
        assert!((height - 400.0).abs() < 0.01);
    }

    #[test]
    fn the_timeline_ratio_clamps_to_the_surface() {
        let surface = Bounds {
            origin: Point {
                x: px(10.),
                y: px(0.),
            },
            size: gpui::size(px(200.), px(20.)),
        };
        assert!(
            (ratio_at(
                Point {
                    x: px(110.),
                    y: px(5.)
                },
                surface
            ) - 0.5)
                .abs()
                < 1e-9
        );
        assert!(
            ratio_at(
                Point {
                    x: px(0.),
                    y: px(5.)
                },
                surface
            ) == 0.0
        );
        assert!(
            ratio_at(
                Point {
                    x: px(400.),
                    y: px(5.)
                },
                surface
            ) == 1.0
        );
    }
}
