//! The video player of one BK2 movie: surface, transport and timeline.
//!
//! The payload is spooled to an anonymous temporary file and read a packet at a
//! time, so memory does not grow with the movie. A worker thread owns the
//! decoding session and the audio device; a small persistent pool converts the
//! decoded frames and the worker presents them in frame order against the
//! device clock. The window sends commands and renders the newest frame it was
//! handed, so the UI thread never touches the decoder, a full queue or a worker
//! join.
//!
//! Frames are converted from limited range BT.601 4:2:0 to the BGRA order the
//! window uploads because every observed payload stores that matrix. An
//! alpha-carrying payload keeps its alpha plane.

use std::collections::BTreeMap;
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
use lforge_media::bink::{Info, Movie, Payload};
use lforge_media::pipeline::{self, Config, Converted, Converter};
use lforge_media::{Resampler, pixel};
use lforge_rage9::kb2::Limits;

use crate::audio::{Output, Sink};
use crate::explorer::Explorer;
use crate::files::core_access::CoreAccess;
use crate::files::{self, Access};
use crate::ui;
use crate::ui::theme;

/// How often a status is published while nothing else changes.
const PUBLISH_INTERVAL: Duration = Duration::from_millis(100);
/// Sound queued ahead of the clock, so the device cannot run dry.
const AUDIO_LEAD_MS: u64 = 200;
/// How far ahead of the playback clock frames are decoded and converted.
///
/// This is the pipeline's prebuffer: deep enough to hide one conversion, short
/// enough that a pause or seek throws away little work.
const PREBUFFER: Duration = Duration::from_millis(150);
/// Lateness that counts as a dropped frame rather than jitter.
const LATE_TOLERANCE: Duration = Duration::from_millis(100);
/// Lag after which the clock is moved to the movie's position.
///
/// A decoder slower than the clip cannot catch up by dropping frames, because
/// packets must be decoded in order; the lag is bounded here and the sound is
/// skipped to match, so the picture keeps moving at the decoder's rate.
const MAX_LAG: Duration = Duration::from_millis(500);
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
    /// Frames decoded for reference state but dropped before conversion.
    dropped: u64,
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
                                .when(status.dropped > 0, |element| {
                                    element.child(format!("{} dropped frames", status.dropped))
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
#[cfg(test)]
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

/// Converts a decoded frame at the output size and hands it to the window now.
///
/// Used for the opening picture, a seek target and a resize, where the frame
/// already on screen has to follow a command before the pipeline has anything
/// newer. The conversion runs on this thread because it is one frame.
fn show_now(
    frame: &VideoFrame,
    output: Option<(u32, u32)>,
    index: u32,
    messages: &SyncSender<Message>,
    status: &mut Status,
) {
    let target = output.unwrap_or((frame.width(), frame.height()));
    let mut pixels = Vec::new();
    if pixel::frame_to_bgra_scaled(frame, &mut pixels, target, pixel::DEFAULT_THREADS).is_none() {
        log::error!("frame {index} has no usable planes");
        status.errors += 1;
        return;
    }
    match files::images::render_bgra(pixels, target.0, target.1) {
        Ok(image) => {
            // A frame the queue cannot take is a presentation delay, and is
            // counted rather than waited for.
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
        }
        Err(reason) => {
            log::error!("frame {index} could not be presented: {reason}");
            status.errors += 1;
        }
    }
}

/// Hands one frame the conversion pool produced to the window.
fn show_converted(
    converted: Converted,
    messages: &SyncSender<Message>,
    status: &mut Status,
) -> VideoFrame {
    if converted.width == 0 || converted.height == 0 {
        log::error!("frame {} converted to nothing", converted.index);
        status.errors += 1;
        return converted.frame;
    }
    match files::images::render_bgra(converted.pixels, converted.width, converted.height) {
        Ok(image) => {
            if messages
                .try_send(Message::Frame(Box::new(FrameEvent {
                    image,
                    index: converted.index,
                    alpha: converted.alpha,
                })))
                .is_err()
            {
                status.late += 1;
            }
            status.frame = converted.index;
        }
        Err(reason) => {
            log::error!("frame {} could not be presented: {reason}", converted.index);
            status.errors += 1;
        }
    }
    converted.frame
}

/// Opens the output device for one track, with the current volume and mute.
fn open_sink(
    info: &Info,
    track: usize,
    volume: f32,
    muted: bool,
) -> (Option<Box<dyn Sink>>, Option<Resampler>, u16) {
    let Some(track) = info.tracks.get(track) else {
        return (None, None, 0);
    };
    let Ok(output) = Output::open(u32::from(track.rate)) else {
        return (None, None, track.channels);
    };
    // The device decides the rate it consumes; the track's own rate is
    // converted to it instead of being played at the wrong speed.
    let resampler = Resampler::new(u32::from(track.rate), output.rate(), track.channels);
    output.set_volume(volume);
    output.set_muted(muted);
    (Some(Box::new(output)), Some(resampler), track.channels)
}

/// Explains a decode stall: what the pipeline holds and where the clock is.
#[allow(clippy::too_many_arguments)]
fn log_starvation(
    movie: &Movie,
    next_present: u32,
    pending: &BTreeMap<u32, Converted>,
    converter: &Converter,
    due: Duration,
    now: Duration,
    sink: Option<&dyn Sink>,
    held: bool,
) {
    log::debug!(
        "waiting for a frame: position={} next={next_present} pending={:?} queue={} inflight={} idle={} due={:.3} now={:.3} played={} queued={} held={held}",
        movie.position(),
        pending.keys().copied().collect::<Vec<_>>(),
        converter.queued(),
        converter.in_flight(),
        converter.idle_frames(),
        due.as_secs_f64(),
        now.as_secs_f64(),
        sink.map_or(0, |sink| sink.played()),
        sink.map_or(0, |sink| sink.queued()),
    );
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
    // The payload is spooled into an anonymous temporary file: memory stays at
    // one frame, seeking is direct, and nothing is written inside the
    // installation. The container's 32-bit offsets and the temporary volume's
    // free space are the limits, and either reports an error rather than a
    // truncated movie.
    let source = match core.spool(&root, &resource, cancel) {
        Ok(source) => source,
        Err(reason) => {
            let _ = messages.try_send(Message::Failed(reason.to_string()));
            return;
        }
    };
    let mut movie = match Movie::open(Payload::File(source), &Limits::addressable()) {
        Ok(movie) => movie,
        Err(reason) => {
            let _ = messages.try_send(Message::Failed(reason.to_string()));
            return;
        }
    };
    let info = movie.info().clone();
    log::debug!(
        "decoder {} payload {} bytes",
        if lforge_bink2::is_available() {
            lforge_bink2::version()
        } else {
            "unavailable".to_string()
        },
        movie.payload_len()
    );

    // Resolution policy: the canvas decides by default, and an override keeps a
    // native or capped output for acceptance runs of a fixed size.
    let policy = OutputPolicy::from_env();
    let mut output = policy.size(info.width, info.height, None);

    // Concurrency follows the largest picture the movie can produce, so a
    // resize does not restart the pool. The queue holds about one prebuffer.
    let workers = pipeline::workers_for(None, (info.width, info.height));
    let rate = info.rate.unwrap_or(30.0).max(1.0);
    let queue = ((PREBUFFER.as_secs_f64() * rate).ceil() as usize).clamp(2, 16);
    let frames = (queue + workers + 1).max(pipeline::DEFAULT_FRAMES);
    let mut converter = Converter::start(Config {
        workers,
        frames,
        queue,
        target: output,
    });
    log::debug!("pipeline workers={workers} frames={frames} queue={queue} output={output:?}");

    let mut volume = 1.0f32;
    let mut muted = false;
    let mut selected = 0usize;
    let (mut sink, mut resampler, channels) = open_sink(&info, selected, volume, muted);
    let mut audio = AudioTrack {
        channels,
        ..AudioTrack::default()
    };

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
        dropped: 0,
        errors: 0,
    };
    let announce = |status: &Status| {
        let _ = messages.try_send(Message::Status(Box::new(status.clone())));
    };
    let _ = messages.try_send(Message::Opened(Box::new(Opened {
        info: info.clone(),
        status: status.clone(),
    })));

    // The opening picture is decoded without starting playback, so the window
    // shows the movie and stays silent until the transport is started.
    let mut held: Option<VideoFrame>;
    let mut next_present: u32;
    let mut scratch = VideoFrame::default();
    match converter.acquire(Duration::from_secs(1)) {
        Some(mut frame) => match movie.decode_next(&mut frame) {
            Ok(index) => {
                show_now(&frame, output, index, messages, &mut status);
                next_present = index.saturating_add(1);
                held = Some(frame);
            }
            Err(reason) => {
                log::error!("worker stopped: {reason}");
                let _ = messages.try_send(Message::Failed(reason.to_string()));
                return;
            }
        },
        None => {
            log::error!("worker stopped: no frame became free");
            let _ = messages.try_send(Message::Failed("no frame became free".to_string()));
            return;
        }
    }
    announce(&status);

    let mut clock = Clock::new();
    clock.start(info.time_of(movie.position()), sink.as_deref());
    let mut audio_cursor = movie.position();
    let mut pushed_frames = 0u64;
    let mut published = Instant::now();
    let mut decode_total = Duration::ZERO;
    let mut convert_total = Duration::ZERO;
    let mut decoded = 0u32;
    let mut converted_count = 0u32;
    let mut audio_total = Duration::ZERO;
    let mut cycle_total = Duration::ZERO;
    let mut wait_total = Duration::ZERO;
    let mut cycle_start = Instant::now();
    let mut high_water = 0usize;
    let mut last_transport = status.transport;
    let mut last_selected = status.selected;
    let mut generation = 0u64;
    let mut pending: BTreeMap<u32, Converted> = BTreeMap::new();
    let mut retry: Option<(u64, u32, Duration, VideoFrame, Duration)> = None;
    let mut reopen_at = Instant::now();
    let mut starved_at: Option<Instant> = None;
    let mut stalls = 0u64;
    let mut gaps = 0u64;
    let mut presented_count = 0u32;
    let mut beat_at = Instant::now();

    loop {
        if cancel.load(Ordering::Relaxed) {
            log::debug!("worker stopped: cancelled");
            return;
        }
        if status.transport != Transport::Ended && beat_at.elapsed() >= Duration::from_secs(2) {
            beat_at = Instant::now();
            log::debug!(
                "beat position={} next={next_present} presented={presented_count} decoded={decoded} dropped={} late={} pending={} queue={} inflight={} idle={}",
                movie.position(),
                status.dropped,
                status.late,
                pending.len(),
                converter.queued(),
                converter.in_flight(),
                converter.idle_frames(),
            );
        }

        // A lost device is reopened at the movie's position, at most once every
        // two seconds; the picture keeps the wall clock in between.
        let lost = sink.as_deref().and_then(|sink| sink.lost());
        if let Some(reason) = lost
            && Instant::now() >= reopen_at
        {
            log::warn!("audio device lost: {reason}");
            let (new_sink, new_resampler, channels) = open_sink(&info, selected, volume, muted);
            audio.pending.clear();
            audio.frame = AudioFrame::default();
            audio.channels = channels;
            resampler = new_resampler;
            sink = new_sink;
            if let Some(sink) = &sink {
                sink.set_playing(status.transport == Transport::Playing);
            }
            audio_cursor = movie.position();
            clock.start(info.time_of(movie.position()), sink.as_deref());
            status.device = sink
                .as_ref()
                .map(|sink| sink.name().to_string())
                .unwrap_or_default();
            reopen_at = Instant::now() + Duration::from_secs(2);
            announce(&status);
        }

        let mut seek_to: Option<f64> = None;
        loop {
            match commands.try_recv() {
                Ok(Command::Play) => {
                    if status.transport != Transport::Playing {
                        status.transport = Transport::Playing;
                        // The sound resumes with the picture on screen; the
                        // queued samples were queued against this same clock.
                        clock.start(info.time_of(status.frame), sink.as_deref());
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
                        clock.start(info.time_of(status.frame), sink.as_deref());
                    }
                }
                Ok(Command::Volume(value)) => {
                    volume = value;
                    if let Some(sink) = &sink {
                        sink.set_volume(value);
                    }
                }
                Ok(Command::Mute(value)) => {
                    muted = value;
                    if let Some(sink) = &sink {
                        sink.set_muted(value);
                    }
                }
                Ok(Command::Canvas(width, height)) => {
                    let wanted = policy.size(info.width, info.height, Some((width, height)));
                    if wanted != output {
                        output = wanted;
                        converter.set_target(output);
                        // Frames converted for the old size are stale, and the
                        // held frame is the only picture worth keeping.
                        generation = generation.wrapping_add(1);
                        converter.purge();
                        for (_, converted) in std::mem::take(&mut pending) {
                            status.dropped += 1;
                            converter.recycle(converted.frame);
                        }
                        if let Some((_, _, _, frame, _)) = retry.take() {
                            status.dropped += 1;
                            converter.recycle(frame);
                        }
                        // The discarded frames will never be shown, so
                        // presentation resumes at the next frame the decoder
                        // produces rather than waiting for one that is gone.
                        next_present = movie.position();
                        if let Some(frame) = held.as_ref() {
                            show_now(frame, output, status.frame, messages, &mut status);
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

        // Take every converted frame, keeping only this generation's work.
        while let Some(converted) = converter.try_next() {
            if converted.generation != generation {
                converter.recycle(converted.frame);
                continue;
            }
            convert_total += converted.convert;
            converted_count = converted_count.saturating_add(1);
            pending.insert(converted.index, converted);
        }
        high_water = high_water.max(converter.queued() + converter.in_flight());

        // Present in frame order, one frame each time its presentation time
        // arrives. Waiting for the clock here is what keeps the picture paced;
        // a frame that is already past is presented immediately and counted.
        if status.transport == Transport::Playing {
            let now = clock.read(sink.as_deref());
            while let Some((&index, converted)) = pending.first_key_value() {
                if index != next_present {
                    if index < next_present {
                        let stale = pending.remove(&index).expect("stale frame");
                        status.dropped += 1;
                        converter.recycle(stale.frame);
                        continue;
                    }
                    gaps = gaps.wrapping_add(1);
                    if gaps.is_multiple_of(400) {
                        log::debug!(
                            "waiting for frame {next_present}: position={} pending={:?} queue={} inflight={} idle={}",
                            movie.position(),
                            pending.keys().copied().collect::<Vec<_>>(),
                            converter.queued(),
                            converter.in_flight(),
                            converter.idle_frames(),
                        );
                    }
                    break;
                }
                let due = converted.due;
                if due > now + Duration::from_millis(2) {
                    break;
                }
                let converted = pending.remove(&index).expect("due frame");
                let late = now > due + LATE_TOLERANCE;
                let frame = show_converted(converted, messages, &mut status);
                if let Some(previous) = held.replace(frame) {
                    converter.recycle(previous);
                }
                next_present = index.saturating_add(1);
                gaps = 0;
                presented_count = presented_count.saturating_add(1);
                if late {
                    status.late += 1;
                }
                if index % 30 == 0 {
                    let drift = now.as_secs_f64() - due.as_secs_f64();
                    log::debug!(
                        "frame {index} drift_ms={:.1} late={} dropped={}",
                        drift * 1000.0,
                        status.late,
                        status.dropped
                    );
                }
            }
        }

        if let Some(ratio) = seek_to {
            let target = ((ratio * f64::from(info.frame_count)).round() as u32)
                .min(info.frame_count.saturating_sub(1));
            generation = generation.wrapping_add(1);
            converter.purge();
            let discarded = pending.len();
            for (_, converted) in std::mem::take(&mut pending) {
                status.dropped += 1;
                converter.recycle(converted.frame);
            }
            if let Some((_, _, _, frame, _)) = retry.take() {
                status.dropped += 1;
                converter.recycle(frame);
            }
            match movie.seek(target, &mut scratch) {
                Ok(_) => {}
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
            // The target frame is shown here: while paused nothing else
            // decodes, and while playing the frame is due now.
            let deadline = Instant::now() + Duration::from_secs(5);
            let frame = loop {
                if let Some(frame) = converter.acquire(Duration::from_millis(20)) {
                    break Some(frame);
                }
                // Purged jobs still finishing hand their frames back through
                // the result channel; take them so a frame is free again.
                while let Some(converted) = converter.try_next() {
                    converter.recycle(converted.frame);
                }
                if Instant::now() >= deadline || cancel.load(Ordering::Relaxed) {
                    break None;
                }
            };
            let Some(mut frame) = frame else {
                log::error!("worker stopped: no frame became free after a seek");
                let _ = messages.try_send(Message::Failed(
                    "no frame became free after a seek".to_string(),
                ));
                return;
            };
            match movie.decode_next(&mut frame) {
                Ok(index) => {
                    show_now(&frame, output, index, messages, &mut status);
                    next_present = index.saturating_add(1);
                    if let Some(previous) = held.replace(frame) {
                        converter.recycle(previous);
                    }
                }
                Err(reason) => {
                    log::error!("worker stopped: {reason}");
                    status.errors += 1;
                    announce(&status);
                    let _ = messages.try_send(Message::Failed(reason.to_string()));
                    return;
                }
            }
            clock.start(info.time_of(status.frame), sink.as_deref());
            if status.transport == Transport::Playing
                && let Some(sink) = &sink
            {
                sink.set_playing(true);
            }
            // A seek out of the end is a position the transport can resume from.
            if status.transport == Transport::Ended {
                status.transport = Transport::Paused;
            }
            if discarded > 0 {
                log::debug!("seek discarded {discarded} queued frames");
            }
            announce(&status);
            published = Instant::now();
            continue;
        }

        if status.transport != Transport::Playing {
            if published.elapsed() >= PUBLISH_INTERVAL {
                published = Instant::now();
                announce(&status);
            }
            std::thread::sleep(Duration::from_millis(20));
            continue;
        }

        if movie.position() >= info.frame_count {
            if pending.is_empty() && converter.in_flight() == 0 {
                status.transport = Transport::Ended;
                if let Some(sink) = &sink {
                    sink.set_playing(false);
                }
                announce(&status);
            }
            std::thread::sleep(Duration::from_millis(5));
            continue;
        }

        // The device is the clock, so it must never run dry: queue the sound of
        // upcoming frames until the queue holds the lead, whatever the picture
        // is doing. Without this the clock stops with the queue and the picture
        // waits for a time that cannot arrive.
        if let Some(sink) = sink.as_deref() {
            let audio_started = Instant::now();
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
            audio_total += audio_started.elapsed();
        }

        // A decoded frame the pool's queue could not take keeps its place, so
        // order is never disturbed to make room.
        if let Some((queued_generation, index, due, frame, decode)) = retry.take() {
            if queued_generation != generation {
                converter.recycle(frame);
            } else {
                match converter.submit(queued_generation, index, due, frame, decode) {
                    Ok(()) => {}
                    Err(frame) => {
                        retry = Some((queued_generation, index, due, *frame, decode));
                        std::thread::sleep(Duration::from_millis(2));
                    }
                }
            }
            continue;
        }

        let index = movie.position();
        let due = info.time_of(index);
        let mut now = clock.read(sink.as_deref());
        cycle_total += cycle_start.elapsed();
        cycle_start = Instant::now();

        // A decoder slower than the clip cannot stay in step by dropping
        // frames: packets have to be decoded in order, so skipping one freezes
        // the picture instead of catching up. The clock is moved to the movie's
        // position instead, with the sound skipped to match, so the picture
        // keeps moving and the lag stays bounded. The rate this misses is
        // reported as lateness, not hidden.
        if now > due + MAX_LAG {
            log::debug!(
                "resync: lag_ms={:.0} position={index}",
                (now - due).as_secs_f64() * 1000.0
            );
            clock.start(due, sink.as_deref());
            audio.pending.clear();
            audio.frame = AudioFrame::default();
            if let Some(resampler) = resampler.as_mut() {
                resampler.reset();
            }
            audio_cursor = index;
            if let Some(sink) = &sink {
                sink.clear();
            }
            now = clock.read(sink.as_deref());
        }

        // Decode up to one prebuffer ahead of the clock, so conversion overlaps
        // the next decode instead of following it.
        if due > now + PREBUFFER {
            stalls = stalls.wrapping_add(1);
            if stalls.is_multiple_of(200) {
                log::debug!(
                    "waiting: position={} due={:.3} now={:.3} played={} queued={} pending={:?} next={next_present}",
                    movie.position(),
                    due.as_secs_f64(),
                    now.as_secs_f64(),
                    sink.as_deref().map_or(0, |sink| sink.played()),
                    sink.as_deref().map_or(0, |sink| sink.queued()),
                    pending.keys().copied().collect::<Vec<_>>(),
                );
            }
            std::thread::sleep(
                (due - now - PREBUFFER).clamp(Duration::from_millis(1), Duration::from_millis(10)),
            );
            wait_total += cycle_start.elapsed();
            cycle_start = Instant::now();
            continue;
        }
        stalls = 0;

        let Some(frame) = converter.acquire(Duration::from_millis(5)) else {
            if starved_at.is_none_or(|since| since.elapsed() >= Duration::from_secs(1)) {
                log_starvation(
                    &movie,
                    next_present,
                    &pending,
                    &converter,
                    due,
                    now,
                    sink.as_deref(),
                    held.is_some(),
                );
                starved_at = Some(Instant::now());
            }
            std::thread::sleep(Duration::from_millis(1));
            continue;
        };
        starved_at = None;
        let mut frame = frame;
        let started = Instant::now();
        let index = match movie.decode_next(&mut frame) {
            Ok(index) => index,
            Err(reason) => {
                log::error!("worker stopped: {reason}");
                status.errors += 1;
                announce(&status);
                let _ = messages.try_send(Message::Failed(reason.to_string()));
                return;
            }
        };
        let decode = started.elapsed();
        decode_total += decode;
        decoded = decoded.saturating_add(1);
        if let Err(frame) = converter.submit(generation, index, due, frame, decode) {
            retry = Some((generation, index, due, *frame, decode));
        }

        // Decode and conversion now run on different threads, so their costs
        // are the stage throughputs, not one worker's serial time.
        if converted_count >= 150 {
            let count = f64::from(converted_count);
            log::debug!(
                "stage decode_ms={:.2} convert_ms={:.2} audio_ms={:.2} cycle_ms={:.2} wait_ms={:.2} over {converted_count} frames decoded={decoded} dropped={} late={} queue={} inflight={} high_water={high_water} pool={}",
                decode_total.as_secs_f64() * 1000.0 / count,
                convert_total.as_secs_f64() * 1000.0 / count,
                audio_total.as_secs_f64() * 1000.0 / count,
                cycle_total.as_secs_f64() * 1000.0 / count,
                wait_total.as_secs_f64() * 1000.0 / count,
                status.dropped,
                status.late,
                converter.queued(),
                converter.in_flight(),
                converter.idle_frames()
            );
            decode_total = Duration::ZERO;
            convert_total = Duration::ZERO;
            audio_total = Duration::ZERO;
            cycle_total = Duration::ZERO;
            wait_total = Duration::ZERO;
            cycle_start = Instant::now();
            converted_count = 0;
            decoded = 0;
            high_water = 0;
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
