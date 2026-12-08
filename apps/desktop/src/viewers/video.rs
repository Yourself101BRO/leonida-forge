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
use lforge_bink2::VideoFrame;
use lforge_media::bink::{Info, Movie, Payload};
use lforge_media::pipeline::{self, Config, Converted, Converter};
use lforge_media::pixel;
use lforge_rage9::kb2::Limits;

use super::video_audio::{AudioTotals, AudioWorker, Transport as AudioTransport};
use crate::explorer::Explorer;
use crate::files::core_access::CoreAccess;
use crate::files::{self, Access};
use crate::ui;
use crate::ui::theme;

/// How often a status is published while nothing else changes.
const PUBLISH_INTERVAL: Duration = Duration::from_millis(100);
/// How far ahead of the playback clock frames are decoded and converted.
///
/// This is the pipeline's prebuffer: deep enough to hide one conversion, short
/// enough that a pause or seek throws away little work.
const PREBUFFER: Duration = Duration::from_millis(150);
/// Lateness that counts as a dropped frame rather than jitter.
const LATE_TOLERANCE: Duration = Duration::from_millis(100);
/// Lag after which the decoder restarts at the next independent frame.
///
/// A decoder slower than the clip cannot catch up by dropping frames alone,
/// because packets must be decoded in order. When it falls this far behind the
/// clock it jumps to the next frame that decodes on its own, so the picture
/// rejoins the timeline instead of sliding into slow motion; audio and the
/// clock are untouched. Without such a frame the picture holds and the player
/// reports the overload.
const RECOVERY_LAG: Duration = Duration::from_millis(250);
/// Longest jump a recovery may take.
///
/// Past this the skip is a bigger defect than holding the picture, so the
/// player reports the overload instead of jumping.
const RECOVERY_SPAN: Duration = Duration::from_secs(2);
/// How long the picture area must hold still before buffers are rebuilt.
const CANVAS_DEBOUNCE: Duration = Duration::from_millis(200);
/// Slack allowed before a frame is treated as not yet due.
const PRESENT_SLACK: Duration = Duration::from_millis(2);
/// How long the picture waits at an anchor for the producer's first fill
/// before real time carries it, so a dead producer cannot freeze playback.
const FIRST_FILL_GRACE: Duration = Duration::from_millis(250);
/// How long the movie's picture may wait for a longer audio track to finish
/// before the transport ends anyway. A longer wait would hold a finished movie
/// open; a shorter one would truncate the tail.
const TAIL_GRACE: Duration = Duration::from_secs(2);

/// A decode stall the acceptance runs can inject, in milliseconds.
///
/// The audio lead has to survive a decoder that blocks, so the seam is the only
/// way to measure it: set `LFORGE_BK2_STALL_MS` and every decode is preceded by
/// that much sleep. Unset, which is the default, costs one variable lookup.
fn injected_stall() -> Option<Duration> {
    std::env::var("LFORGE_BK2_STALL_MS")
        .ok()
        .and_then(|value| value.parse::<u64>().ok())
        .filter(|millis| *millis > 0)
        .map(Duration::from_millis)
}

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
    /// Frames the timeline passed without presenting them, by recovery or
    /// because a newer frame was already due.
    skipped: u64,
    /// The decoder could not keep up and no keyframe ahead allowed a restart.
    overload: bool,
    /// Frames the window queue refused, so the window never saw them.
    unsent: u64,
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

/// Where every decoded frame ended up.
///
/// A decoded frame reaches the window, is thrown away before conversion, is
/// thrown away after conversion, or is still held when the transport ends.
/// Those four are disjoint, so their sum has to equal the number of decoded
/// frames. Anything else means a path lost a frame without accounting for it.
#[derive(Default)]
struct Ledger {
    decoded: u64,
    /// Frames handed to the window.
    shown: u64,
    /// Frames recycled straight after decode because their time had passed.
    late: u64,
    /// Conversion results for a generation that had already been dropped.
    stale: u64,
    /// Converted frames a newer one overtook, or that presentation had passed.
    overtaken: u64,
    /// Converted frames and queued jobs discarded by a seek or a resize.
    purged: u64,
    /// Decoded frames a full queue gave back while their generation was live.
    returned: u64,
    /// Converted frames still held when the movie reached its end.
    left: u64,
    /// Frames sent again without decoding, after a resize.
    repaints: u64,
}

impl Ledger {
    fn discarded(&self) -> u64 {
        self.late + self.stale + self.overtaken + self.purged + self.returned + self.left
    }

    fn total(&self) -> u64 {
        self.shown + self.discarded()
    }

    fn consistent(&self) -> bool {
        self.total() == self.decoded
    }
}

/// Where the movie's frames went over the whole timeline, not just the decoded
/// ones.
///
/// `decoded` and `recovery_skipped` are the two ways the decoder accounts for
/// a frame before the position it reached. `not_decoded` is the rest of the
/// timeline the transport never attempted, which under overload is the part
/// after the picture gave up. `unexplained` must be zero: it is a frame between
/// zero and the final position that neither counter covers. A deliberate seek
/// adds frames it passed, and a backward seek decodes frames twice, so the
/// exact identity is only claimed for uninterrupted playback.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct FrameSpan {
    covered: u64,
    not_decoded: u64,
    unexplained: u64,
    exact: bool,
}

fn frame_span(
    frame_count: u32,
    decoded: u64,
    recovery_skipped: u64,
    seek_skipped: u64,
    user_seeks: u64,
    final_position: u32,
) -> FrameSpan {
    let total = u64::from(frame_count);
    let position = u64::from(final_position);
    let covered = decoded
        .saturating_add(recovery_skipped)
        .saturating_add(seek_skipped);
    let not_decoded = total.saturating_sub(position);
    let unexplained = position.saturating_sub(covered);
    let exact = user_seeks == 0 && unexplained == 0 && covered.saturating_add(not_decoded) == total;
    FrameSpan {
        covered,
        not_decoded,
        unexplained,
        exact,
    }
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
    /// Frames the window drew. At most one per tick, because a frame that
    /// arrives while another is waiting replaces it.
    painted: u32,
    /// A frame is in place and has not been drawn yet.
    needs_paint: bool,
    /// Frames received over the window's whole life, and frames drawn.
    received_total: u64,
    painted_total: u64,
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
            painted: 0,
            needs_paint: false,
            received_total: 0,
            painted_total: 0,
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
        if self.needs_paint {
            self.needs_paint = false;
            self.painted = self.painted.saturating_add(1);
            self.painted_total = self.painted_total.saturating_add(1);
        }
        if self.applied > 0 && self.applied_since.elapsed() >= Duration::from_secs(5) {
            let seconds = self.applied_since.elapsed().as_secs_f64();
            log::debug!(
                "ui applied {} frames, drew {} in {:.2}s ({:.1} drawn fps)",
                self.applied,
                self.painted,
                seconds,
                f64::from(self.painted) / seconds
            );
            self.applied = 0;
            self.painted = 0;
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
                self.received_total = self.received_total.saturating_add(1);
                self.needs_paint = true;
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
                    if status.transport == Transport::Ended && shown.transport != Transport::Ended {
                        log::debug!(
                            "window totals received={} drawn={} unsent={} last_frame={}",
                            self.received_total,
                            self.painted_total,
                            status.unsent,
                            status.frame
                        );
                    }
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
                                .when(status.skipped > 0, |element| {
                                    element.child(format!("{} frames skipped", status.skipped))
                                })
                                .when(status.overload, |element| {
                                    element.text_color(rgb(theme::ERROR)).child(
                                        "Video behind: the decoder cannot keep up; audio and time continue",
                                    )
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

/// What the media clock needs from the audio producer.
///
/// The producer owns the device, so the picture reads published counters
/// instead of the device: device frames consumed, frames still queued and the
/// rate they are counted at. That is all the clock needs, and none of it can
/// block the picture.
trait AudioClock {
    fn rate(&self) -> u32;
    fn played(&self) -> u64;
    fn queued(&self) -> usize;
    /// Whether the stream has played out, so an empty queue is the end rather
    /// than starvation.
    fn ended(&self) -> bool;
}

impl AudioClock for AudioWorker {
    fn rate(&self) -> u32 {
        AudioWorker::rate(self)
    }

    fn played(&self) -> u64 {
        AudioWorker::played(self)
    }

    fn queued(&self) -> usize {
        AudioWorker::queued(self)
    }

    fn ended(&self) -> bool {
        AudioWorker::ended(self)
    }
}

/// Media time of the picture on screen.
///
/// While audio plays, the device is the clock: media time is the anchor plus
/// the samples the device has consumed. A silent movie, or a device that has
/// stopped consuming, uses real time instead, so media time never slows down to
/// match the picture. Pause holds the current media time; resume continues from
/// it against the samples that are still queued, so no part of the sound is
/// counted twice or skipped.
struct Clock {
    /// Media time at the anchor.
    origin: Duration,
    /// Device frames consumed at the anchor.
    played_base: u64,
    /// Device frame rate the counter advances at.
    rate: u32,
    /// Real time at the anchor.
    wall_base: Instant,
    /// Where media time was when the device ran dry, and when that happened.
    starved: Option<(Duration, Instant)>,
    /// Media time held while paused.
    frozen: Option<Duration>,
    /// Whether the device has carried any sound since the anchor. Before that
    /// an empty queue means "not started", not "ran dry".
    audio_seen: bool,
    /// How often the queue ran dry since the movie was opened. This is the
    /// picture falling back to real time, which is not the same as the device
    /// inserting silence; the device reports that separately.
    underruns: u64,
}

impl Clock {
    fn new() -> Self {
        Self {
            origin: Duration::ZERO,
            played_base: 0,
            rate: 0,
            wall_base: Instant::now(),
            starved: None,
            frozen: None,
            audio_seen: false,
            underruns: 0,
        }
    }

    fn underruns(&self) -> u64 {
        self.underruns
    }

    /// Fixes the media time at an anchor and the device count it belongs to.
    /// An acknowledgement carries both, so samples the device played between
    /// the command and the anchor are counted exactly once.
    fn anchor(&mut self, at: Duration, played: u64, rate: u32) {
        self.origin = at;
        self.played_base = played;
        self.rate = rate;
        self.wall_base = Instant::now();
        self.starved = None;
        self.frozen = None;
        self.audio_seen = false;
    }

    /// Anchors on the producer's live counters.
    fn anchor_live(&mut self, at: Duration, audio: Option<&dyn AudioClock>) {
        let played = audio.map_or(0, |audio| audio.played());
        let rate = audio.map_or(0, |audio| audio.rate());
        self.anchor(at, played, rate);
    }

    /// Holds the media time where it is, for a transport that is not playing.
    /// Loading a movie or seeking while paused must not count towards the
    /// movie's own time.
    fn hold(&mut self, at: Duration) {
        self.origin = at;
        self.wall_base = Instant::now();
        self.starved = None;
        self.frozen = Some(at);
    }

    /// Holds the current media time while the transport is paused.
    fn pause(&mut self, audio: Option<&dyn AudioClock>) {
        self.frozen = Some(self.read(audio));
    }

    /// Continues from the held media time. The queued samples are still ahead
    /// of it, so the device and the clock restart together.
    fn resume(&mut self, audio: Option<&dyn AudioClock>) {
        if let Some(at) = self.frozen.take() {
            self.anchor_live(at, audio);
        }
    }

    /// Media time at a device frame count.
    fn device_value(&self, played: u64) -> Duration {
        let rate = f64::from(self.rate.max(1));
        let played = played.saturating_sub(self.played_base) as f64 / rate;
        self.origin + Duration::from_secs_f64(played)
    }

    fn read(&mut self, audio: Option<&dyn AudioClock>) -> Duration {
        if let Some(at) = self.frozen {
            return at;
        }
        let Some(audio) = audio.filter(|audio| audio.rate() > 0) else {
            return self.origin + self.wall_base.elapsed();
        };
        if audio.queued() > 0 || audio.played() > self.played_base {
            self.audio_seen = true;
        }
        // A device with nothing left to play cannot advance the clock. At the
        // end of a movie, or after the queue ran dry, real time carries the
        // media time forward from wherever the two last agreed, so media time
        // never slows down to match the picture and never runs backwards when
        // the queue refills.
        if audio.queued() == 0 {
            if audio.ended() {
                // The stream played out. Its count is final, and real time
                // carries any remainder to the movie's duration without
                // counting silence that was never inserted.
                return self
                    .device_value(audio.played())
                    .max(self.origin + self.wall_base.elapsed());
            }
            if !self.audio_seen {
                // Nothing has been queued yet: the picture waits at the anchor
                // for the producer's first fill. That is not starvation, and
                // holding (rather than counting real time) keeps the clock from
                // jumping back when the device starts. After a short grace the
                // wall clock carries it, so a dead producer cannot freeze the
                // picture.
                let waited = self.wall_base.elapsed();
                return self.origin + waited.saturating_sub(FIRST_FILL_GRACE);
            }
            return match self.starved {
                Some((at, since)) => at + since.elapsed(),
                None => {
                    let at = self
                        .device_value(audio.played())
                        .max(self.origin + self.wall_base.elapsed());
                    self.starved = Some((at, Instant::now()));
                    self.underruns += 1;
                    at
                }
            };
        }
        if let Some((at, since)) = self.starved {
            // The queue is filling again. Return to the device once its own
            // count has caught up with the real-time reading, so the clock
            // rejoins the sound without ever moving backwards.
            let wall = at + since.elapsed();
            let device = self.device_value(audio.played());
            if device >= wall {
                self.starved = None;
                return device;
            }
            return wall;
        }
        self.device_value(audio.played())
    }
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
            // A frame the queue cannot take never reaches the window, so it is
            // reported apart from a frame that merely arrived late.
            if messages
                .try_send(Message::Frame(Box::new(FrameEvent {
                    image,
                    index,
                    alpha: frame.has_alpha(),
                })))
                .is_err()
            {
                status.unsent += 1;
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
                status.unsent += 1;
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

/// Sample rate of one track, or zero when the movie has none.
fn track_rate(info: &Info, track: usize) -> u32 {
    info.tracks
        .get(track)
        .map_or(0, |track| u32::from(track.rate))
}

/// The source sample a media time lands on for one track.
fn sample_at(info: &Info, track: usize, at: Duration) -> u64 {
    let rate = f64::from(track_rate(info, track));
    (at.as_secs_f64() * rate).round().max(0.0) as u64
}

/// Media time of one source sample.
fn time_at_sample(info: &Info, track: usize, sample: u64) -> Duration {
    let rate = f64::from(track_rate(info, track).max(1));
    Duration::from_secs_f64(sample as f64 / rate)
}

/// The transport the audio producer should follow.
fn audio_transport(transport: Transport) -> AudioTransport {
    match transport {
        Transport::Playing => AudioTransport::Playing,
        _ => AudioTransport::Paused,
    }
}

/// Anchors the media clock at `at` for a restarted timeline. A transport that is
/// not playing holds the time there, so a paused seek or a movie that has only
/// just loaded does not advance the movie's own time.
fn anchor_clock(
    clock: &mut Clock,
    transport: Transport,
    at: Duration,
    audio: Option<&dyn AudioClock>,
) {
    clock.anchor_live(at, audio);
    if transport != Transport::Playing {
        clock.hold(at);
    }
}

/// Reports where every frame and every audio sample of a finished movie went.
///
/// The frame counts are separate populations, so a reader can check that the
/// movie's own count is the sum of what was decoded and what recovery skipped,
/// and that every decoded frame is either shown, discarded for a stated reason,
/// or still held. The audio counts separate what the decoder produced, what the
/// device queue accepted, and what the device consumed; the device's own
/// underrun count is reported apart from the picture's clock fallbacks, because
/// only the first means silence was inserted.
#[allow(clippy::too_many_arguments)]
fn log_reconcile(
    ledger: &Ledger,
    recovery_skipped: u64,
    seek_skipped: u64,
    user_seeks: u64,
    final_position: u32,
    stalls_injected: u64,
    info: &Info,
    audio: AudioTotals,
    clock_fallbacks: u64,
    stall: Option<Duration>,
    status: &Status,
    closing: bool,
) {
    let span = frame_span(
        info.frame_count,
        ledger.decoded,
        recovery_skipped,
        seek_skipped,
        user_seeks,
        final_position,
    );
    log::debug!(
        "reconcile frames={} decoded={} recovery_skipped={} seek_skipped={} user_seeks={} covered={} not_decoded={} unexplained={} span_exact={} shown={} late_dropped={} stale={} overtaken={} purged={} returned={} left={} repaints={} unsent={} decoded_accounted={} decoded_consistent={} stalls_injected={stalls_injected} stall_ms={}",
        info.frame_count,
        ledger.decoded,
        recovery_skipped,
        seek_skipped,
        user_seeks,
        span.covered,
        span.not_decoded,
        span.unexplained,
        span.exact,
        ledger.shown,
        ledger.late,
        ledger.stale,
        ledger.overtaken,
        ledger.purged,
        ledger.returned,
        ledger.left,
        ledger.repaints,
        status.unsent,
        ledger.total(),
        ledger.consistent(),
        stall.map_or(0, |stall| stall.as_millis())
    );
    let source_seconds = if audio.source_rate > 0 {
        audio.decoded as f64 / f64::from(audio.source_rate)
    } else {
        0.0
    };
    let device_seconds = if audio.device_rate > 0 {
        audio.played as f64 / f64::from(audio.device_rate)
    } else {
        0.0
    };
    let declared_seconds = audio.declared as f64 / f64::from(audio.source_rate.max(1));
    let underruns_before_end = audio.underruns.saturating_sub(audio.end_underruns);
    // Every device frame the queue accepted either played, was discarded by an
    // intentional command, was lost with a device, or is still queued. The last
    // of those is only allowed for a run that was cut short: at the end of the
    // timeline the queue has drained, so anything left there is a truncated tail
    // and the identity must say so.
    let queued = if closing { audio.queued as u64 } else { 0 };
    let unaccounted = audio
        .pushed
        .saturating_sub(audio.played)
        .saturating_sub(audio.discarded)
        .saturating_sub(audio.lost)
        .saturating_sub(queued);
    log::debug!(
        "reconcile audio records={} decoded_src_frames={} pushed_dev_frames={} played_dev_frames={} queued_dev_frames={} discarded_dev_frames={} lost_dev_frames={} unaccounted_dev_frames={unaccounted} audio_exact={} repositions={} device_underruns={} underruns_before_end={underruns_before_end} end_underruns={} clock_fallbacks={clock_fallbacks} reopens={} errors={} declared_src_frames={} source_rate={} device_rate={} src_s={source_seconds:.3} dev_s={device_seconds:.3} declared_s={declared_seconds:.3}",
        audio.records,
        audio.decoded,
        audio.pushed,
        audio.played,
        audio.queued,
        audio.discarded,
        audio.lost,
        unaccounted == 0,
        audio.repositions,
        audio.underruns,
        audio.end_underruns,
        audio.reopens,
        audio.errors,
        audio.declared,
        audio.source_rate,
        audio.device_rate
    );
}

/// Accounts for what the pool still holds and logs the run, for the exits that
/// are not the end of the timeline: the window closing, and a decode or a seek
/// that failed.
///
/// Queued jobs and finished results the window will never see are purged and
/// counted. Frames a worker is still converting cannot be taken back, so they
/// are counted as held and the ledger still adds up; the process ends the
/// thread right after, so they live no longer than one conversion.
#[allow(clippy::too_many_arguments)]
fn log_abort(
    ledger: &mut Ledger,
    pending: &BTreeMap<u32, Converted>,
    converter: &Converter,
    recovery_skipped: u64,
    seek_skipped: u64,
    user_seeks: u64,
    position: u32,
    stalls_injected: u64,
    info: &Info,
    audio: AudioTotals,
    clock_fallbacks: u64,
    stall: Option<Duration>,
    status: &Status,
) {
    ledger.purged += converter.purge() as u64;
    while let Some(converted) = converter.try_next() {
        converter.recycle(converted.frame);
        ledger.purged += 1;
    }
    ledger.left = (pending.len() as u64).saturating_add(converter.in_flight() as u64);
    log_reconcile(
        ledger,
        recovery_skipped,
        seek_skipped,
        user_seeks,
        position,
        stalls_injected,
        info,
        audio,
        clock_fallbacks,
        stall,
        status,
        true,
    );
}

/// The newest converted frame whose presentation time has come.
///
/// Showing anything older would hold back the frame the clock is asking for, so
/// the older frames are obsolete the moment a newer one is due.
fn newest_due(pending: &BTreeMap<u32, Converted>, now: Duration) -> Option<u32> {
    let due_now = now + PRESENT_SLACK;
    pending
        .iter()
        .rev()
        .find(|(_, converted)| converted.due <= due_now)
        .map(|(&index, _)| index)
}

/// The frame a recovery jump should land on, if one is worth taking.
///
/// `position` is where the decoder stopped and `here` the frame the media clock
/// shows. A jump is only useful when it lands on an independent frame ahead of
/// the decoder and no further than `RECOVERY_SPAN` from the clock: a longer jump
/// skips more than holding the picture does, and with no independent frame at
/// all there is nothing to restart from.
fn recovery_target(
    position: u32,
    here: u32,
    rate: f64,
    independent: impl Fn(u32) -> Option<u32>,
) -> Option<u32> {
    let span = (rate * RECOVERY_SPAN.as_secs_f64()).ceil() as u32;
    match independent(here.max(position)) {
        Some(restart)
            if restart > position && restart <= here.max(position).saturating_add(span) =>
        {
            Some(restart)
        }
        _ => None,
    }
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
    audio: Option<&dyn AudioClock>,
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
        audio.map_or(0, |audio| audio.played()),
        audio.map_or(0, |audio| audio.queued()),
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
    // A frame the pool would spend more than its largest budget on is refused
    // instead of multiplied by the frame count.
    let native = (info.width, info.height);
    let each = pipeline::frame_bytes(native, output);
    if each > pipeline::MAX_FRAME_BYTES {
        let _ = messages.try_send(Message::Failed(format!(
            "a {}x{} frame holds {each} bytes, more than the {} byte limit",
            info.width,
            info.height,
            pipeline::MAX_FRAME_BYTES
        )));
        return;
    }
    let frames = pipeline::pool_frames(workers, queue, native, output, pipeline::DEFAULT_BUDGET);
    let pool = pipeline::pool_bytes(frames, native, output);
    let mut converter = Converter::start(Config {
        workers,
        frames,
        queue,
        target: output,
    });
    log::debug!(
        "pipeline workers={workers} frames={frames} queue={queue} output={output:?} frame_bytes={each} pool_bytes={pool}"
    );

    let volume = 1.0f32;
    let muted = false;
    let mut selected = 0usize;
    // The sound has its own thread, its own decoders and its own device over a
    // duplicated payload. Spawning waits only for the device and the container
    // index, never for a decode, and the picture never calls into it.
    let audio = AudioWorker::spawn(movie.duplicate_payload(), &info, selected, volume, muted);

    let mut status = Status {
        transport: Transport::Paused,
        frame: 0,
        total: info.frame_count,
        duration: info.duration(),
        tracks: info.tracks.len(),
        selected,
        device: audio.device(),
        late: 0,
        dropped: 0,
        skipped: 0,
        overload: false,
        unsent: 0,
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
    let mut ledger = Ledger::default();
    // Only ever set by an acceptance run; see `injected_stall`.
    let stall = injected_stall();
    let mut held: Option<VideoFrame>;
    let mut next_present: u32;
    let mut scratch = VideoFrame::default();
    match converter.acquire(Duration::from_secs(1)) {
        Some(mut frame) => match movie.decode_next(&mut frame) {
            Ok(index) => {
                ledger.decoded += 1;
                ledger.shown += 1;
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
    let paused_at = info.time_of(movie.position());
    clock.anchor_live(paused_at, Some(&audio));
    clock.hold(paused_at);
    let mut recovery_skipped = 0u64;
    let mut seek_skipped = 0u64;
    let mut user_seeks = 0u64;
    let mut stalls_injected = 0u64;
    // Every transport command carries its own generation, so an answer the
    // producer sends for an older one is recognised and ignored.
    let mut transport_generation = 0u64;
    let mut published = Instant::now();
    let mut decode_total = Duration::ZERO;
    let mut convert_total = Duration::ZERO;
    let mut decoded = 0u32;
    let mut converted_count = 0u32;
    let mut cycle_total = Duration::ZERO;
    let mut wait_total = Duration::ZERO;
    let mut present_total = Duration::ZERO;
    let mut drain_total = Duration::ZERO;
    let mut acquire_total = Duration::ZERO;
    let mut cycle_start = Instant::now();
    let mut high_water = 0usize;
    let mut last_transport = status.transport;
    let mut last_selected = status.selected;
    let mut generation = 0u64;
    let mut pending: BTreeMap<u32, Converted> = BTreeMap::new();
    let mut retry: Option<(u64, u32, Duration, VideoFrame, Duration)> = None;
    let mut starved_at: Option<Instant> = None;
    // When the picture reached the end of its own timeline, so a longer audio
    // track is not waited for forever.
    let mut timeline_done_at: Option<Instant> = None;
    let mut tail_warned = false;
    let mut stalls = 0u64;
    let mut presented_count = 0u32;
    let mut beat_at = Instant::now();
    let mut overload_since: Option<Instant> = None;

    loop {
        if cancel.load(Ordering::Relaxed) {
            log::debug!("worker stopped: cancelled");
            log_abort(
                &mut ledger,
                &pending,
                &converter,
                recovery_skipped,
                seek_skipped,
                user_seeks,
                movie.position(),
                stalls_injected,
                &info,
                audio.totals(),
                clock.underruns(),
                stall,
                &status,
            );
            return;
        }
        if status.transport != Transport::Ended && beat_at.elapsed() >= Duration::from_secs(2) {
            beat_at = Instant::now();
            log::debug!(
                "beat position={} next={next_present} presented={presented_count} decoded={decoded} dropped={} skipped={} late={} overload={} pending={} queue={} inflight={} idle={} audio_played={} audio_queued={} audio_records={}",
                movie.position(),
                status.dropped,
                status.skipped,
                status.late,
                status.overload,
                pending.len(),
                converter.queued(),
                converter.in_flight(),
                converter.idle_frames(),
                audio.played(),
                audio.queued(),
                audio.totals().records,
            );
        }

        let mut seek_to: Option<f64> = None;
        loop {
            match commands.try_recv() {
                Ok(Command::Play) => {
                    if status.transport != Transport::Playing {
                        status.transport = Transport::Playing;
                        transport_generation = transport_generation.wrapping_add(1);
                        // Media time resumes where it stopped. The queued
                        // samples were queued against this same clock, so the
                        // sound continues instead of being queued again.
                        audio.play(transport_generation);
                        clock.resume(Some(&audio));
                    }
                }
                Ok(Command::Pause) => {
                    status.transport = Transport::Paused;
                    transport_generation = transport_generation.wrapping_add(1);
                    audio.pause(transport_generation);
                    clock.pause(Some(&audio));
                }
                Ok(Command::Restart) => {
                    seek_to = Some(0.0);
                    status.transport = Transport::Playing;
                }
                Ok(Command::Stop) => {
                    seek_to = Some(0.0);
                    status.transport = Transport::Paused;
                }
                Ok(Command::Seek(ratio)) => seek_to = Some(ratio),
                Ok(Command::Select(track)) => {
                    if track < info.tracks.len() {
                        let previous = status.selected;
                        selected = track;
                        status.selected = track;
                        log::debug!("track {previous} -> {track} at frame {}", status.frame);
                        // The producer owns the audio decoders, so the new
                        // track starts from the sample the picture is on. It
                        // acknowledges the position, and the clock anchors on
                        // that answer rather than on an assumption.
                        transport_generation = transport_generation.wrapping_add(1);
                        let sample = sample_at(&info, selected, info.time_of(status.frame));
                        let ack = audio.select(
                            transport_generation,
                            selected,
                            sample,
                            audio_transport(status.transport),
                        );
                        let at = ack.map_or_else(
                            || info.time_of(status.frame),
                            |ack| time_at_sample(&info, selected, ack.sample),
                        );
                        if let Some(ack) = ack {
                            clock.anchor(at, ack.played, audio.rate());
                        } else {
                            anchor_clock(&mut clock, status.transport, at, Some(&audio));
                        }
                    }
                }
                Ok(Command::Volume(value)) => {
                    log::debug!("volume {:.2}", value);
                    audio.volume(value);
                }
                Ok(Command::Mute(value)) => {
                    log::debug!("muted {value}");
                    audio.mute(value);
                }
                Ok(Command::Canvas(width, height)) => {
                    let wanted = policy.size(info.width, info.height, Some((width, height)));
                    if wanted != output {
                        output = wanted;
                        converter.set_target(output);
                        // Frames converted for the old size are stale, and the
                        // held frame is the only picture worth keeping.
                        generation = generation.wrapping_add(1);
                        ledger.purged += converter.purge() as u64;
                        for (_, converted) in std::mem::take(&mut pending) {
                            ledger.purged += 1;
                            status.dropped += 1;
                            converter.recycle(converted.frame);
                        }
                        if let Some((_, _, _, frame, _)) = retry.take() {
                            ledger.purged += 1;
                            status.dropped += 1;
                            converter.recycle(frame);
                        }
                        // The discarded frames will never be shown, so
                        // presentation resumes at the next frame the decoder
                        // produces rather than waiting for one that is gone.
                        next_present = movie.position();
                        if status.overload {
                            status.overload = false;
                            overload_since = None;
                        }
                        if let Some(frame) = held.as_ref() {
                            ledger.repaints += 1;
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
                    log_abort(
                        &mut ledger,
                        &pending,
                        &converter,
                        recovery_skipped,
                        seek_skipped,
                        user_seeks,
                        movie.position(),
                        stalls_injected,
                        &info,
                        audio.totals(),
                        clock.underruns(),
                        stall,
                        &status,
                    );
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
        let drain_start = Instant::now();
        while let Some(converted) = converter.try_next() {
            if converted.generation != generation {
                ledger.stale += 1;
                converter.recycle(converted.frame);
                continue;
            }
            convert_total += converted.convert;
            converted_count = converted_count.saturating_add(1);
            pending.insert(converted.index, converted);
        }
        high_water = high_water.max(converter.queued() + converter.in_flight());
        drain_total += drain_start.elapsed();

        // Present the newest frame whose time has come. A frame that is due
        // while a newer one is already due is obsolete: showing it would delay
        // the picture the clock is asking for, so it is dropped and counted.
        // The clock is never moved to meet a slowed picture.
        if status.transport == Transport::Playing {
            let now = clock.read(Some(&audio));
            while let Some(index) = newest_due(&pending, now) {
                let converted = pending.remove(&index).expect("due frame");
                if index < next_present {
                    ledger.overtaken += 1;
                    status.skipped += 1;
                    converter.recycle(converted.frame);
                    continue;
                }
                let overtaken: Vec<u32> = pending.range(..index).map(|(&older, _)| older).collect();
                for older in overtaken {
                    if let Some(stale) = pending.remove(&older) {
                        ledger.overtaken += 1;
                        status.skipped += 1;
                        converter.recycle(stale.frame);
                    }
                }
                let due = converted.due;
                let late = now > due + LATE_TOLERANCE;
                let shown = Instant::now();
                let frame = show_converted(converted, messages, &mut status);
                present_total += shown.elapsed();
                ledger.shown += 1;
                if let Some(previous) = held.replace(frame) {
                    converter.recycle(previous);
                }
                next_present = index.saturating_add(1);
                presented_count = presented_count.saturating_add(1);
                if late {
                    status.late += 1;
                }
                if index % 30 == 0 {
                    let drift = now.as_secs_f64() - due.as_secs_f64();
                    log::debug!(
                        "frame {index} drift_ms={:.1} late={} dropped={} skipped={}",
                        drift * 1000.0,
                        status.late,
                        status.dropped,
                        status.skipped
                    );
                }
                break;
            }
        }

        if let Some(ratio) = seek_to {
            let target = ((ratio * f64::from(info.frame_count)).round() as u32)
                .min(info.frame_count.saturating_sub(1));
            let from_seek = movie.position();
            generation = generation.wrapping_add(1);
            ledger.purged += converter.purge() as u64;
            let discarded = pending.len();
            for (_, converted) in std::mem::take(&mut pending) {
                ledger.purged += 1;
                status.dropped += 1;
                converter.recycle(converted.frame);
            }
            if let Some((_, _, _, frame, _)) = retry.take() {
                ledger.purged += 1;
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
                    log_abort(
                        &mut ledger,
                        &pending,
                        &converter,
                        recovery_skipped,
                        seek_skipped,
                        user_seeks,
                        movie.position(),
                        stalls_injected,
                        &info,
                        audio.totals(),
                        clock.underruns(),
                        stall,
                        &status,
                    );
                    return;
                }
            }
            user_seeks = user_seeks.saturating_add(1);
            if target > from_seek {
                seek_skipped = seek_skipped.saturating_add(u64::from(target - from_seek));
            }
            // The producer is positioned at the sample the target frame's
            // time maps to. It acknowledges the sample it actually resumed at,
            // which is not the frame index: a record can hold many frames of
            // samples, so seeking by record would move the sound by up to a
            // record. The clock anchors on the answer.
            transport_generation = transport_generation.wrapping_add(1);
            let sample = sample_at(&info, selected, info.time_of(target));
            let ack = audio.seek(
                transport_generation,
                sample,
                audio_transport(status.transport),
            );
            let at = ack.map_or_else(
                || info.time_of(target),
                |ack| time_at_sample(&info, selected, ack.sample),
            );
            if let Some(ack) = ack {
                clock.anchor(at, ack.played, audio.rate());
                if status.transport != Transport::Playing {
                    clock.hold(at);
                }
            } else {
                anchor_clock(&mut clock, status.transport, at, Some(&audio));
            }
            // A seek out of the end is a position the transport can resume from.
            if status.transport == Transport::Ended {
                status.transport = Transport::Paused;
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
                log_abort(
                    &mut ledger,
                    &pending,
                    &converter,
                    recovery_skipped,
                    seek_skipped,
                    user_seeks,
                    movie.position(),
                    stalls_injected,
                    &info,
                    audio.totals(),
                    clock.underruns(),
                    stall,
                    &status,
                );
                return;
            };
            match movie.decode_next(&mut frame) {
                Ok(index) => {
                    ledger.decoded += 1;
                    ledger.shown += 1;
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
                    log_abort(
                        &mut ledger,
                        &pending,
                        &converter,
                        recovery_skipped,
                        seek_skipped,
                        user_seeks,
                        movie.position(),
                        stalls_injected,
                        &info,
                        audio.totals(),
                        clock.underruns(),
                        stall,
                        &status,
                    );
                    return;
                }
            }
            // A seek breaks the timeline, so a new one starts at the frame on
            // screen and any overload is over.
            status.overload = false;
            overload_since = None;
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
                status.device = audio.device();
                announce(&status);
            }
            std::thread::sleep(Duration::from_millis(20));
            continue;
        }

        // The movie's picture is over when its own timeline is, not when the
        // decoder has produced its last frame. Decoding runs ahead of the
        // clock, so ending on the frame count alone would cut the sound off
        // before its end, and under overload the picture never reaches its last
        // frame at all. The sound has its own timeline: a track longer than the
        // picture keeps the transport open until its queue drains, and a track
        // shorter than the picture does not hold the end back. The wait is
        // bounded, and a tail that does not finish is reported, never trimmed.
        let finished = movie.position() >= info.frame_count || status.overload;
        let timeline_done = finished
            && clock.read(Some(&audio)) >= info.duration()
            && pending.is_empty()
            && converter.in_flight() == 0;
        if timeline_done {
            if timeline_done_at.is_none() {
                timeline_done_at = Some(Instant::now());
            }
            let audio_done = !audio.available() || audio.ended();
            let grace_over = timeline_done_at.is_some_and(|at| at.elapsed() > TAIL_GRACE);
            if audio_done || grace_over {
                if !audio_done && !tail_warned {
                    tail_warned = true;
                    log::warn!(
                        "audio tail did not finish within {:?}: played={} queued={}",
                        TAIL_GRACE,
                        audio.played(),
                        audio.queued()
                    );
                }
                ledger.left = pending.len() as u64;
                status.transport = Transport::Ended;
                log::debug!(
                    "end: position={} overload={} audio_ended={}",
                    movie.position(),
                    status.overload,
                    audio.ended()
                );
                log_reconcile(
                    &ledger,
                    recovery_skipped,
                    seek_skipped,
                    user_seeks,
                    movie.position(),
                    stalls_injected,
                    &info,
                    audio.totals(),
                    clock.underruns(),
                    stall,
                    &status,
                    false,
                );
                announce(&status);
                std::thread::sleep(Duration::from_millis(5));
                continue;
            }
        }

        // With no frames left there is nothing to decode, so the loop only
        // keeps the clock going until the timeline is over. An overload is
        // different: the decoder may still be restartable at a keyframe, so it
        // falls through to the recovery check.
        if movie.position() >= info.frame_count {
            std::thread::sleep(Duration::from_millis(5));
            continue;
        }

        // A decoded frame the pool's queue could not take keeps its place, so
        // order is never disturbed to make room.
        if let Some((queued_generation, index, due, frame, decode)) = retry.take() {
            if queued_generation != generation {
                ledger.returned += 1;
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
        let now = clock.read(Some(&audio));
        cycle_total += cycle_start.elapsed();
        cycle_start = Instant::now();

        // A decoder slower than the clip cannot stay in step by presenting
        // frames late: packets decode in order, so a dependent frame needs the
        // ones before it. Once the lag is past the tolerance the decoder
        // restarts at an independent frame still ahead of the clock. Neither
        // the clock nor the sound is touched, so media time keeps its real rate
        // and the audio continues; only the picture moves forward, and the
        // frames it passed over are counted as skipped. A restart further ahead
        // than RECOVERY_SPAN would skip more than holding the picture does, and
        // with no independent frame left there is nothing to restart from: in
        // both cases the picture holds and the overload state reports it.
        if now > due + RECOVERY_LAG {
            let lag = now - due;
            let here = info.frame_at(now);
            match recovery_target(index, here, rate, |from| {
                movie.next_independent_at_or_after(from)
            }) {
                Some(restart) => {
                    if let Err(reason) = movie.seek(restart, &mut scratch) {
                        log::error!("worker stopped: recovery seek {reason}");
                        status.errors += 1;
                        announce(&status);
                        let _ = messages.try_send(Message::Failed(reason.to_string()));
                        return;
                    }
                    // Work from the line the decoder just left is not the same
                    // timeline any more.
                    generation = generation.wrapping_add(1);
                    ledger.purged += converter.purge() as u64;
                    for older in pending
                        .range(..restart)
                        .map(|(&older, _)| older)
                        .collect::<Vec<_>>()
                    {
                        if let Some(converted) = pending.remove(&older) {
                            ledger.overtaken += 1;
                            status.skipped += 1;
                            converter.recycle(converted.frame);
                        }
                    }
                    if let Some((_, _, _, frame, _)) = retry.take() {
                        ledger.purged += 1;
                        converter.recycle(frame);
                    }
                    status.skipped += u64::from(restart.saturating_sub(index));
                    recovery_skipped += u64::from(restart.saturating_sub(index));
                    next_present = restart;
                    if status.overload {
                        status.overload = false;
                        announce(&status);
                    }
                    overload_since = None;
                    log::debug!(
                        "recovery: from={index} to={restart} lag_ms={:.0} skipped={}",
                        lag.as_secs_f64() * 1000.0,
                        status.skipped
                    );
                    continue;
                }
                _ => {
                    if overload_since.is_none() {
                        log::warn!(
                            "overload: no independent frame within {:.0} ms after {here}, holding at {index} lag_ms={:.0}",
                            RECOVERY_SPAN.as_secs_f64() * 1000.0,
                            lag.as_secs_f64() * 1000.0
                        );
                        status.overload = true;
                        overload_since = Some(Instant::now());
                        announce(&status);
                    }
                    std::thread::sleep(Duration::from_millis(10));
                    continue;
                }
            }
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
                    audio.played(),
                    audio.queued(),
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

        let acquire_start = Instant::now();
        let Some(frame) = converter.acquire(Duration::from_millis(5)) else {
            if starved_at.is_none_or(|since| since.elapsed() >= Duration::from_secs(1)) {
                log_starvation(
                    &movie,
                    next_present,
                    &pending,
                    &converter,
                    due,
                    now,
                    Some(&audio),
                    held.is_some(),
                );
                starved_at = Some(Instant::now());
            }
            std::thread::sleep(Duration::from_millis(1));
            continue;
        };
        starved_at = None;
        acquire_total += acquire_start.elapsed();
        let mut frame = frame;
        if let Some(stall) = stall {
            stalls_injected = stalls_injected.saturating_add(1);
            std::thread::sleep(stall);
        }
        let started = Instant::now();
        let index = match movie.decode_next(&mut frame) {
            Ok(index) => index,
            Err(reason) => {
                log::error!("worker stopped: {reason}");
                status.errors += 1;
                announce(&status);
                let _ = messages.try_send(Message::Failed(reason.to_string()));
                log_abort(
                    &mut ledger,
                    &pending,
                    &converter,
                    recovery_skipped,
                    seek_skipped,
                    user_seeks,
                    movie.position(),
                    stalls_injected,
                    &info,
                    audio.totals(),
                    clock.underruns(),
                    stall,
                    &status,
                );
                return;
            }
        };
        let decode = started.elapsed();
        decode_total += decode;
        decoded = decoded.saturating_add(1);
        ledger.decoded += 1;
        // A frame whose time has already gone cannot be shown without holding
        // back the frame after it, so it returns to the pool unconverted. The
        // decode itself cannot be skipped: the frames after it depend on it,
        // which is what makes conversion the cheapest place to drop it.
        let shown_at = clock.read(Some(&audio));
        if info.time_of(index) + LATE_TOLERANCE < shown_at {
            ledger.late += 1;
            status.skipped += 1;
            converter.recycle(frame);
            next_present = next_present.max(index.saturating_add(1));
            for older in pending
                .range(..index)
                .map(|(&older, _)| older)
                .collect::<Vec<_>>()
            {
                if let Some(converted) = pending.remove(&older) {
                    ledger.overtaken += 1;
                    status.skipped += 1;
                    converter.recycle(converted.frame);
                }
            }
            if index.is_multiple_of(30) {
                log::debug!(
                    "dropped frame {index} late_ms={:.0} skipped={}",
                    (shown_at - info.time_of(index)).as_secs_f64() * 1000.0,
                    status.skipped
                );
            }
        } else if let Err(frame) = converter.submit(generation, index, due, frame, decode) {
            retry = Some((generation, index, due, *frame, decode));
        }

        // Decode and conversion now run on different threads, so their costs
        // are the stage throughputs, not one worker's serial time.
        if converted_count >= 150 {
            let count = f64::from(converted_count);
            log::debug!(
                "stage decode_ms={:.2} convert_ms={:.2} present_ms={:.2} drain_ms={:.2} acquire_ms={:.2} cycle_ms={:.2} wait_ms={:.2} over {converted_count} frames decoded={decoded} dropped={} skipped={} late={} overload={} queue={} inflight={} high_water={high_water} pool={}",
                decode_total.as_secs_f64() * 1000.0 / count,
                convert_total.as_secs_f64() * 1000.0 / count,
                present_total.as_secs_f64() * 1000.0 / count,
                drain_total.as_secs_f64() * 1000.0 / count,
                acquire_total.as_secs_f64() * 1000.0 / count,
                cycle_total.as_secs_f64() * 1000.0 / count,
                wait_total.as_secs_f64() * 1000.0 / count,
                status.dropped,
                status.skipped,
                status.late,
                status.overload,
                converter.queued(),
                converter.in_flight(),
                converter.idle_frames()
            );
            decode_total = Duration::ZERO;
            convert_total = Duration::ZERO;
            cycle_total = Duration::ZERO;
            wait_total = Duration::ZERO;
            present_total = Duration::ZERO;
            drain_total = Duration::ZERO;
            acquire_total = Duration::ZERO;
            cycle_start = Instant::now();
            converted_count = 0;
            decoded = 0;
            high_water = 0;
        }
        if index % 150 == 0 && audio.available() {
            let totals = audio.totals();
            log::debug!(
                "audio pushed={} played={} queued={} track={} device={} seconds={:.2}",
                totals.pushed,
                totals.played,
                totals.queued,
                info.tracks.get(selected).map_or(0, |track| track.rate),
                totals.device_rate,
                due.as_secs_f64()
            );
        }
        if published.elapsed() >= PUBLISH_INTERVAL {
            published = Instant::now();
            status.device = audio.device();
            announce(&status);
        }
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    use lforge_bink2::Plane;
    use std::sync::atomic::{AtomicU64, AtomicUsize};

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

    /// A device whose queue and play position the test moves by hand.
    struct FakeSink {
        played: AtomicU64,
        queued: AtomicUsize,
        ended: AtomicBool,
    }

    impl FakeSink {
        fn new(queued: usize) -> Self {
            Self {
                played: AtomicU64::new(0),
                queued: AtomicUsize::new(queued),
                ended: AtomicBool::new(false),
            }
        }

        /// Consumes `frames` of queued audio.
        fn play(&self, frames: u64) {
            self.played.fetch_add(frames, Ordering::Relaxed);
            let left = u64::try_from(self.queued())
                .unwrap_or(0)
                .saturating_sub(frames);
            self.queued
                .store(usize::try_from(left).unwrap_or(0), Ordering::Relaxed);
        }

        /// Queues `frames` more without consuming any.
        fn fill(&self, frames: usize) {
            self.queued.fetch_add(frames, Ordering::Relaxed);
        }

        /// Empties the queue, as a device would when it stops.
        fn clear(&self) {
            self.queued.store(0, Ordering::Relaxed);
        }
    }

    impl AudioClock for FakeSink {
        fn rate(&self) -> u32 {
            48_000
        }

        fn queued(&self) -> usize {
            self.queued.load(Ordering::Relaxed)
        }

        fn played(&self) -> u64 {
            self.played.load(Ordering::Relaxed)
        }

        fn ended(&self) -> bool {
            self.ended.load(Ordering::Relaxed)
        }
    }

    fn secs(value: f64) -> Duration {
        Duration::from_secs_f64(value)
    }

    #[test]
    fn media_time_follows_the_device_not_the_wall() {
        let sink = FakeSink::new(96_000);
        let mut clock = Clock::new();
        clock.anchor(secs(1.0), 0, sink.rate());
        // One second of samples the device has consumed.
        sink.play(48_000);
        assert_eq!(clock.read(Some(&sink)), secs(2.0));
        sink.play(24_000);
        assert_eq!(clock.read(Some(&sink)), secs(2.5));
    }

    #[test]
    fn a_pause_holds_the_time_and_resume_does_not_count_the_queue_twice() {
        let sink = FakeSink::new(24_000);
        let mut clock = Clock::new();
        clock.anchor(Duration::ZERO, 0, sink.rate());
        // A tenth of a second played, a lead still queued.
        sink.play(4_800);
        let at_pause = clock.read(Some(&sink));
        assert_eq!(at_pause, secs(0.1));

        clock.pause(Some(&sink));
        // The device is stopped, so nothing is consumed while paused.
        assert_eq!(clock.read(Some(&sink)), at_pause);

        clock.resume(Some(&sink));
        assert_eq!(clock.read(Some(&sink)), at_pause);
        // The lead queued before the pause plays once, from the held time.
        sink.play(4_800);
        assert_eq!(clock.read(Some(&sink)), secs(0.2));
    }

    #[test]
    fn an_underrun_moves_the_clock_to_real_time_and_never_backwards() {
        let sink = FakeSink::new(24_000);
        let mut clock = Clock::new();
        clock.anchor(Duration::ZERO, 0, sink.rate());
        sink.play(4_800);
        let before = clock.read(Some(&sink));
        assert_eq!(before, secs(0.1));
        sink.clear();
        let starved = clock.read(Some(&sink));
        assert!(starved >= before);
        // A refilled queue does not pull media time back to the samples; the
        // real-time reading keeps counting from where the queue ran dry.
        sink.fill(24_000);
        sink.play(4_800);
        let after = clock.read(Some(&sink));
        assert!(after >= starved);
        assert!(after >= secs(0.1));
    }

    #[test]
    fn a_silent_movie_runs_on_real_time() {
        let mut clock = Clock::new();
        clock.anchor(secs(3.0), 0, 0);
        let read = clock.read(None);
        assert!(read >= secs(3.0));
        assert!(read < secs(3.5));
    }

    #[test]
    fn an_overloaded_span_accounts_for_every_frame() {
        // 450 frames, 5 decoded, 316 passed by recovery restarts, ended at 321.
        let span = frame_span(450, 5, 316, 0, 0, 321);
        assert_eq!(span.covered, 321);
        assert_eq!(span.not_decoded, 129);
        assert_eq!(span.unexplained, 0);
        assert!(span.exact);
    }

    #[test]
    fn a_span_with_a_gap_between_decoded_and_position_is_not_exact() {
        let span = frame_span(450, 5, 308, 0, 0, 321);
        assert_eq!(span.covered, 313);
        assert_eq!(span.not_decoded, 129);
        assert_eq!(span.unexplained, 8);
        assert!(!span.exact);
    }

    #[test]
    fn a_seek_is_reported_without_claiming_an_exact_span() {
        let span = frame_span(900, 33, 613, 355, 1, 756);
        assert_eq!(span.covered, 1001);
        assert_eq!(span.not_decoded, 144);
        assert_eq!(span.unexplained, 0);
        assert!(!span.exact);
    }

    #[test]
    fn recovery_lands_on_the_next_independent_frame_within_the_span() {
        // A keyframe every 40 frames at 30 fps.
        let keyframes = |from: u32| {
            let next = from.div_ceil(40) * 40;
            Some(next)
        };
        // Behind by a few frames: the next keyframe is the restart.
        assert_eq!(recovery_target(10, 40, 30.0, keyframes), Some(40));
        // A whole GOP behind: the restart is the keyframe after the clock.
        assert_eq!(recovery_target(10, 100, 30.0, keyframes), Some(120));
    }

    #[test]
    fn a_long_gop_without_an_independent_frame_holds_the_picture() {
        // The only independent frame is the first one.
        let keyframes = |_from: u32| None::<u32>;
        assert_eq!(recovery_target(10, 400, 30.0, keyframes), None);
    }

    #[test]
    fn a_restart_beyond_the_span_holds_the_picture() {
        // The only frames ahead decode on their own 30 seconds away.
        let keyframes = |_from: u32| Some(900u32);
        assert_eq!(recovery_target(10, 400, 30.0, keyframes), None);
        // Two seconds ahead is still worth the jump.
        let keyframes = |_from: u32| Some(460u32);
        assert_eq!(recovery_target(400, 400, 30.0, keyframes), Some(460));
    }

    fn converted(index: u32, due: Duration) -> Converted {
        Converted {
            generation: 1,
            index,
            due,
            frame: frame(&[16, 16, 16, 16], (128, 128)),
            pixels: Vec::new(),
            width: 2,
            height: 2,
            alpha: false,
            decode: Duration::ZERO,
            convert: Duration::ZERO,
        }
    }

    #[test]
    fn the_newest_due_frame_is_the_one_presented() {
        let mut pending = BTreeMap::new();
        pending.insert(4, converted(4, secs(0.4)));
        pending.insert(5, converted(5, secs(0.5)));
        pending.insert(6, converted(6, secs(0.6)));
        // Nothing is due yet.
        assert_eq!(newest_due(&pending, secs(0.3)), None);
        // 4 and 5 are both due; 5 is the newest, so 4 is obsolete.
        assert_eq!(newest_due(&pending, secs(0.52)), Some(5));
        assert_eq!(newest_due(&pending, secs(0.9)), Some(6));
    }
}
